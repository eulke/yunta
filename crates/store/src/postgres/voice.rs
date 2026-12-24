//! PostgreSQL persistence for what the agents of a run said and did.

use yunta_domain::id::{RunId, SessionId, Timestamp};

use crate::postgres::{get_client, lock_run_xact, pg_err, PostgresStore};
use crate::traits::StoreError;
use crate::voice::{from_column, keep_voice_sql, to_column, VoiceRecord};

impl PostgresStore {
    /// Keeps `records` together: a reader finds all of them or none.
    pub fn keep_voice(&self, records: &[VoiceRecord]) -> Result<(), StoreError> {
        let pool = self.pool();
        let records = records.to_vec();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let keep = tx
                .prepare_cached(keep_voice_sql!(
                    "$1::TEXT",
                    "$2::TEXT",
                    "$3::BIGINT",
                    "$4::BIGINT",
                    "$5::BIGINT",
                    "$6::TEXT",
                    "$7::TEXT"
                ))
                .await
                .map_err(pg_err)?;
            for record in &records {
                // The deletion of the run takes the same lock. Without it, a row inserted while
                // the deletion is under way would see the run still there and outlive it.
                lock_run_xact(&tx, record.run.as_str()).await?;
                tx.execute(
                    &keep,
                    &[
                        &record.run.as_str(),
                        &record.session.as_str(),
                        &to_column(record.first_seq),
                        &to_column(record.seq),
                        &record.at.as_millis(),
                        &record.kind,
                        &record.body,
                    ],
                )
                .await
                .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)
        })
    }

    /// The last `limit` rows of `session` that start before the frame `before`, oldest first.
    /// Without `before`, the last ones it has.
    pub fn voice_before(
        &self,
        run: &RunId,
        session: &SessionId,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<VoiceRecord>, StoreError> {
        let pool = self.pool();
        let (run, session) = (run.clone(), session.clone());
        let before = to_column(before.unwrap_or(u64::MAX));
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT first_seq, seq, at, kind, body FROM run_voice
                     WHERE run_id = $1 AND session_id = $2 AND first_seq < $3
                     ORDER BY first_seq DESC LIMIT $4",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&run.as_str(), &session.as_str(), &before, &limit])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .iter()
                .rev()
                .map(|row| VoiceRecord {
                    run: run.clone(),
                    session: session.clone(),
                    first_seq: from_column(row.get(0)),
                    seq: from_column(row.get(1)),
                    at: Timestamp::from_millis(row.get(2)),
                    kind: row.get(3),
                    body: row.get(4),
                })
                .collect())
        })
    }
}
