//! What the agents of a run said and did, kept beside the event log.
//!
//! These rows are a record of their own, like the places a person opened: no event holds these
//! words, so a rebuild of the tables derived from the log leaves them alone and could not bring
//! them back. An event per message would also move the revision of the run, and an answer a
//! person is signing would go stale while an agent talks.
//!
//! The store keeps rows as it gets them. How the frames of a live turn become rows, and how rows
//! become what a reader sees, belongs to the engine.

use rusqlite::params;
use yunta_domain::id::{RunId, SessionId, Timestamp};

use crate::sqlite::SqliteStore;
use crate::traits::StoreError;

/// One stretch of prose, or one tool call in its latest state, of one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceRecord {
    pub run: RunId,
    pub session: SessionId,
    /// The first frame the row covers. With the run and the session, it names the row.
    pub first_seq: u64,
    /// The last frame the row covers.
    pub seq: u64,
    /// When the first frame was heard.
    pub at: Timestamp,
    pub kind: String,
    /// What was said or done, as the engine wrote it.
    pub body: String,
}

/// The rows of `records` whose run exists: a turn that outlives the deletion of its run writes
/// nothing back. The latest state of a row replaces the one before it.
macro_rules! keep_voice_sql {
    ($run:literal, $session:literal, $first:literal, $seq:literal, $at:literal, $kind:literal, $body:literal) => {
        concat!(
            "INSERT INTO run_voice (run_id, session_id, first_seq, seq, at, kind, body) SELECT ",
            $run,
            ", ",
            $session,
            ", ",
            $first,
            ", ",
            $seq,
            ", ",
            $at,
            ", ",
            $kind,
            ", ",
            $body,
            " WHERE EXISTS (SELECT 1 FROM runs WHERE run_id = ",
            $run,
            ") ",
            "ON CONFLICT (run_id, session_id, first_seq) DO UPDATE SET ",
            "seq = excluded.seq, kind = excluded.kind, body = excluded.body"
        )
    };
}
pub(crate) use keep_voice_sql;

pub(crate) fn to_column(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

pub(crate) fn from_column(seq: i64) -> u64 {
    u64::try_from(seq).unwrap_or(0)
}

impl SqliteStore {
    /// Keeps `records` together: a reader finds all of them or none.
    pub fn keep_voice(&self, records: &[VoiceRecord]) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        {
            let mut keep =
                tx.prepare_cached(keep_voice_sql!("?1", "?2", "?3", "?4", "?5", "?6", "?7"))?;
            for record in records {
                keep.execute(params![
                    record.run.as_str(),
                    record.session.as_str(),
                    to_column(record.first_seq),
                    to_column(record.seq),
                    record.at.as_millis(),
                    record.kind,
                    record.body,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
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
        let conn = self.lock_reader()?;
        let mut stmt = conn.prepare_cached(
            "SELECT first_seq, seq, at, kind, body FROM run_voice
             WHERE run_id = ?1 AND session_id = ?2 AND first_seq < ?3
             ORDER BY first_seq DESC LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                run.as_str(),
                session.as_str(),
                to_column(before.unwrap_or(u64::MAX)),
                i64::try_from(limit).unwrap_or(i64::MAX),
            ],
            |row| {
                Ok(VoiceRecord {
                    run: run.clone(),
                    session: session.clone(),
                    first_seq: from_column(row.get(0)?),
                    seq: from_column(row.get(1)?),
                    at: Timestamp::from_millis(row.get(2)?),
                    kind: row.get(3)?,
                    body: row.get(4)?,
                })
            },
        )?;
        let mut records = rows.collect::<Result<Vec<_>, _>>()?;
        records.reverse();
        Ok(records)
    }
}
