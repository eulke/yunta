//! PostgreSQL persistence for continuous learning signals and proposals,
//! flaky test registries, and aggregate metrics summaries.

use yunta_domain::learning::{LearningProposal, LearningSignal};
use yunta_domain::metrics::{
    EconomicsMetrics, FlakyTestRecord, FlowMetrics, HarnessHealthMetrics, MetricsSummaryView,
    QualityReworkMetrics,
};

use crate::postgres::{get_client, pg_err, PostgresStore, POSTGRES_LEARNING_EVENTS_LOCK_KEY};
use crate::traits::StoreError;

/// Default basis-points denominator representing 100.00% clean delivery rate.
const BASIS_POINTS_WHOLE: u64 = 10_000;

impl PostgresStore {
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
                match serde_json::from_str::<LearningSignal>(&raw) {
                    Ok(mut sig) => {
                        sig.signal_seq = u64::try_from(seq_i).unwrap_or(0);
                        out.push(sig);
                    }
                    Err(err) => {
                        tracing::warn!(
                            signal_seq = seq_i,
                            error = %err,
                            "skipping unreadable postgres learning_events row"
                        );
                    }
                }
            }
            Ok(out)
        })
    }

    /// Lists learning signals strictly after `since_seq`, optionally filtered to `project_id`
    /// in SQL before `LIMIT` so busy tenants never starve other projects.
    pub fn list_learning_signals_for_project(
        &self,
        project_id: Option<&str>,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<LearningSignal>, StoreError> {
        let Some(proj_str) = project_id else {
            return self.list_learning_signals(since_seq, limit);
        };
        let pool = self.pool();
        let proj = proj_str.to_string();
        let since_i = i64::try_from(since_seq).unwrap_or(i64::MAX);
        let limit_i = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT signal_seq, body_json::text
                     FROM learning_events
                     WHERE signal_seq > $1
                       AND kind <> 'sequence_allocated'
                       AND body_json->>'project_id' = $2
                     ORDER BY signal_seq ASC LIMIT $3",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&since_i, &proj, &limit_i])
                .await
                .map_err(pg_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let seq_i: i64 = row.get(0);
                let raw: String = row.get(1);
                match serde_json::from_str::<LearningSignal>(&raw) {
                    Ok(mut sig) => {
                        sig.signal_seq = u64::try_from(seq_i).unwrap_or(0);
                        out.push(sig);
                    }
                    Err(err) => {
                        tracing::warn!(
                            signal_seq = seq_i,
                            error = %err,
                            "skipping unreadable postgres learning_events row"
                        );
                    }
                }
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

    /// Prunes `learning_events` rows older than `cutoff_ms` while preserving sequence sentinel rows.
    pub fn prune_learning_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "DELETE FROM learning_events
                     WHERE at_ms < $1 AND kind <> 'sequence_allocated'",
                )
                .await
                .map_err(pg_err)?;
            let deleted = client.execute(&stmt, &[&cutoff_ms]).await.map_err(pg_err)?;
            Ok(usize::try_from(deleted).unwrap_or(0))
        })
    }

    /// Prunes `flaky_tests` observations older than `cutoff_ms`.
    pub fn prune_metrics_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("DELETE FROM flaky_tests WHERE last_seen_ms < $1")
                .await
                .map_err(pg_err)?;
            let deleted = client.execute(&stmt, &[&cutoff_ms]).await.map_err(pg_err)?;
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
                match serde_json::from_str::<LearningProposal>(&raw) {
                    Ok(proposal) => out.push(proposal),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "skipping unreadable postgres learning_proposals row"
                        );
                    }
                }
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
        self.compute_metrics_summary_for_project(None)
    }

    /// Computes a [`MetricsSummaryView`] optionally filtered to a single tenant `project_id`.
    pub fn compute_metrics_summary_for_project(
        &self,
        project_id: Option<&str>,
    ) -> Result<MetricsSummaryView, StoreError> {
        self.compute_metrics_summary_for_project_since(project_id, None)
    }

    /// Computes a [`MetricsSummaryView`] optionally filtered to `project_id` and inclusive `since_ms`.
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
        /// Reference baseline price in cents per 1M weighted tokens when per-run cost is unset.
        const BASELINE_CENTS_PER_MILLION_TOKENS: u64 = 300;
        /// One million tokens scaling divisor for cost estimation.
        const ONE_MILLION_TOKENS: u64 = 1_000_000;

        let pool = self.pool();
        let project_owned = project_id.map(str::to_string);
        let since_floor = since_ms.unwrap_or(i64::MIN);
        let end = until_ms.unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let row = if let Some(ref proj) = project_owned {
                client
                    .query_one(
                        "SELECT
                            COUNT(*)::BIGINT,
                            COALESCE(SUM(CASE WHEN r.status = 'running' THEN 1 ELSE 0 END), 0)::BIGINT,
                            COALESCE(SUM(CASE WHEN r.status = 'waiting' THEN 1 ELSE 0 END), 0)::BIGINT,
                            COALESCE(SUM(CASE WHEN r.status = 'finished' THEN 1 ELSE 0 END), 0)::BIGINT,
                            COALESCE(SUM(CASE WHEN r.outcome = 'delivered' THEN 1 ELSE 0 END), 0)::BIGINT,
                            COALESCE(CAST(PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY GREATEST(r.updated_at_ms - r.created_at_ms, 0)) FILTER (WHERE r.status = 'finished') AS BIGINT), 0),
                            COALESCE(SUM(r.reroutes), 0)::BIGINT,
                            COALESCE(SUM(r.open_findings), 0)::BIGINT,
                            COALESCE(SUM(CASE WHEN r.confined THEN 1 ELSE 0 END), 0)::BIGINT,
                            COALESCE(SUM(CASE WHEN r.untrusted_gated THEN 1 ELSE 0 END), 0)::BIGINT,
                            COALESCE(SUM(r.engine_faults), 0)::BIGINT,
                            COALESCE(SUM(r.weighted_tokens), 0)::BIGINT,
                            COALESCE(SUM(r.cache_read_tokens), 0)::BIGINT,
                            COALESCE(SUM(r.estimated_cost_cents), 0)::BIGINT
                         FROM runs r
                         LEFT JOIN run_starters rs ON rs.run_id = r.run_id
                         WHERE COALESCE(NULLIF(rs.project_id, ''), NULLIF(NULLIF(r.project_id, ''), '01J00000000000000000000000'), 'default') = $1
                           AND r.created_at_ms >= $2 AND r.created_at_ms < $3",
                        &[proj, &since_floor, &end],
                    )
                    .await
                    .map_err(pg_err)?
            } else {
                client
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
                         FROM runs
                         WHERE created_at_ms >= $1 AND created_at_ms < $2",
                        &[&since_floor, &end],
                    )
                    .await
                    .map_err(pg_err)?
            };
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

            let q_row = if let Some(ref proj) = project_owned {
                client
                    .query_one(
                        "SELECT COALESCE(SUM(CASE WHEN quarantined THEN 1 ELSE 0 END), 0)::BIGINT
                         FROM flaky_tests WHERE project_id = $1 AND last_seen_ms >= $2 AND last_seen_ms < $3",
                        &[proj, &since_floor, &end],
                    )
                    .await
                    .map_err(pg_err)?
            } else {
                client
                    .query_one(
                        "SELECT COALESCE(SUM(CASE WHEN quarantined THEN 1 ELSE 0 END), 0)::BIGINT
                         FROM flaky_tests WHERE last_seen_ms >= $1 AND last_seen_ms < $2",
                        &[&since_floor, &end],
                    )
                    .await
                    .map_err(pg_err)?
            };
            let quarantined_flaky: i64 = q_row.get(0);

            let policy_refusals: i64 = if project_owned.is_some() {
                0
            } else {
                let audit_row = client
                    .query_one(
                        "SELECT COUNT(*)::BIGINT FROM audit WHERE NOT allowed AND at_ms >= $1 AND at_ms < $2",
                        &[&since_floor, &end],
                    )
                    .await
                    .map_err(pg_err)?;
                audit_row.get(0)
            };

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
            window: Some(yunta_domain::metrics::MetricsWindow {since_ms, until_ms}),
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
                cost_basis: Some(if recorded_cost_u>0 {
                    yunta_domain::metrics::CostBasis::Recorded
                } else {
                    yunta_domain::metrics::CostBasis::WeightedTokens
                }),
                    total_weighted_tokens: weighted_u,
                    total_cache_read_tokens: cache_u,
                    avg_weighted_tokens_per_run: avg_tokens,
                    estimated_cost_cents,
                }),
            })
        })
    }
}
