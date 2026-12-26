//! What people asked about a run on the side, and what answering cost.
//!
//! Two tables, because they live for different lengths of time. `side_chat` holds the words of
//! each exchange, by run and person, and goes with the run. `side_chat_spending` holds what each
//! exchange was charged and no word of it: a person's day has one ceiling over every run, so
//! deleting a run gives none of that room back. A charge of a run that is gone is dropped once it
//! is older than the day it counts in.
//!
//! No event holds either, for the reason the voice of a run has none: an answer a person is
//! signing would go stale while somebody asks. Every read and every write names the person, and
//! the words are the engine's: the store tells an exchange that is still open from one that
//! ended, and nothing else about it.

use rusqlite::{params, OptionalExtension as _, TransactionBehavior};
use yunta_domain::id::{RunId, Timestamp};

use crate::sqlite::SqliteStore;
use crate::traits::StoreError;
use crate::voice::{from_column, to_column};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SideChatKey {
    pub run: RunId,
    /// Who asks, as the engine names them. No method lets a caller choose it.
    pub person: String,
}

#[derive(Debug, Clone)]
pub struct SideQuestion {
    pub chat: SideChatKey,
    pub at: Timestamp,
    /// The exchange, as the engine writes it.
    pub body: String,
    /// The id under which the gateway counts what this exchange spends.
    pub ledger: RunId,
    pub limits: SideChatLimits,
}

/// Measured from the caller's clock.
#[derive(Debug, Clone, Copy)]
pub struct SideChatLimits {
    /// An exchange still open that was asked before this is lost: nobody answers it.
    pub lost_before: Timestamp,
    /// What the person was charged from here on counts against their day.
    pub day_start: Timestamp,
    pub day: SideChatDay,
}

/// How much a person may ask in a day, in weighted tokens, and what one question takes of it
/// until its real cost is known.
#[derive(Debug, Clone, Copy)]
pub struct SideChatDay {
    /// `None` puts no ceiling on it.
    pub ceiling: Option<u64>,
    /// What a question reserves while the day has that much left.
    pub question: u64,
    /// The least of the day a question goes on with. Less would be spent before its answer.
    pub least: u64,
}

impl SideChatDay {
    /// What a question reserves once `spent` of the day is gone. `None` when it does not fit.
    #[must_use]
    pub fn reserves(&self, spent: u64) -> Option<u64> {
        let Some(ceiling) = self.ceiling else {
            return Some(self.question);
        };
        let left = ceiling.saturating_sub(spent);
        // A whole day below the least still has one question in it.
        (left >= self.least.min(ceiling)).then_some(left.min(self.question))
    }
}

/// Only `Opened` wrote the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideChatOpening {
    Opened {
        id: u64,
        /// What it is charged until its real cost is known.
        reserved: u64,
    },
    /// This person has another question open in this run.
    Busy,
    /// Too little is left of this person's day.
    OverCeiling,
    RunGone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SideChatRecord {
    pub id: u64,
    pub at: Timestamp,
    /// Still being answered, as far as the store knows.
    pub open: bool,
    pub body: String,
    pub charge: SideChatCharge,
}

/// What one exchange was charged: its reservation until the real cost replaces it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SideChatCharge {
    pub weighted_tokens: u64,
    /// Absent while no provider gave a price.
    pub cost_usd: Option<f64>,
}

/// Drops the charges that count in nobody's day and whose exchange went with its run.
macro_rules! drop_old_charges_sql {
    ($before:literal) => {
        concat!(
            "DELETE FROM side_chat_spending WHERE at < ",
            $before,
            " AND NOT EXISTS (SELECT 1 FROM side_chat WHERE side_chat.run_id = side_chat_spending.run_id ",
            "AND side_chat.person = side_chat_spending.person AND side_chat.id = side_chat_spending.id)"
        )
    };
}
pub(crate) use drop_old_charges_sql;

impl SqliteStore {
    /// One transaction, so two questions of one person never both pass a check only one of them
    /// fits.
    pub fn open_side_exchange(
        &self,
        question: &SideQuestion,
    ) -> Result<SideChatOpening, StoreError> {
        let run = question.chat.run.as_str();
        let person = question.chat.person.as_str();
        let limits = question.limits;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run_exists: bool = tx
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM runs WHERE run_id = ?1)")?
            .query_row([run], |r| r.get(0))?;
        if !run_exists {
            return Ok(SideChatOpening::RunGone);
        }
        let open_since: Option<i64> = tx
            .prepare_cached("SELECT at FROM side_chat WHERE run_id = ?1 AND person = ?2 AND open")?
            .query_row([run, person], |r| r.get(0))
            .optional()?;
        if open_since.is_some_and(|at| at >= limits.lost_before.as_millis()) {
            return Ok(SideChatOpening::Busy);
        }
        let spent: i64 = tx
            .prepare_cached(
                "SELECT COALESCE(SUM(weighted_tokens), 0) FROM side_chat_spending
                 WHERE person = ?1 AND at >= ?2",
            )?
            .query_row(params![person, limits.day_start.as_millis()], |r| r.get(0))?;
        let Some(reserved) = limits.day.reserves(from_column(spent)) else {
            return Ok(SideChatOpening::OverCeiling);
        };
        tx.prepare_cached(
            "UPDATE side_chat SET open = FALSE WHERE run_id = ?1 AND person = ?2 AND open",
        )?
        .execute([run, person])?;
        tx.prepare_cached(drop_old_charges_sql!("?1"))?
            .execute([limits.day_start.as_millis()])?;
        let id: i64 = tx
            .prepare_cached(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM side_chat WHERE run_id = ?1 AND person = ?2",
            )?
            .query_row([run, person], |r| r.get(0))?;
        tx.prepare_cached(
            "INSERT INTO side_chat (run_id, person, id, at, open, body, ledger)
             VALUES (?1, ?2, ?3, ?4, TRUE, ?5, ?6)",
        )?
        .execute(params![
            run,
            person,
            id,
            question.at.as_millis(),
            question.body,
            question.ledger.as_str(),
        ])?;
        tx.prepare_cached(
            "INSERT INTO side_chat_spending (run_id, person, id, at, weighted_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            run,
            person,
            id,
            question.at.as_millis(),
            to_column(reserved),
        ])?;
        tx.commit()?;
        Ok(SideChatOpening::Opened {
            id: from_column(id),
            reserved,
        })
    }

    /// Writes an exchange over its own open row, and says whether it was still open. One that
    /// ended, was asked before `lost_before`, or went with its run is left as it is.
    pub fn write_side_exchange(
        &self,
        chat: &SideChatKey,
        id: u64,
        body: &str,
        open: bool,
        lost_before: Timestamp,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let written = conn
            .prepare_cached(
                "UPDATE side_chat SET body = ?4, open = ?5
                 WHERE run_id = ?1 AND person = ?2 AND id = ?3 AND open AND at >= ?6",
            )?
            .execute(params![
                chat.run.as_str(),
                chat.person,
                to_column(id),
                body,
                open,
                lost_before.as_millis(),
            ])?;
        Ok(written == 1)
    }

    /// Replaces the reservation of an exchange with what it cost, whatever came of its answer.
    pub fn charge_side_exchange(
        &self,
        chat: &SideChatKey,
        id: u64,
        charge: SideChatCharge,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "UPDATE side_chat_spending SET weighted_tokens = ?4, cost_usd = ?5
             WHERE run_id = ?1 AND person = ?2 AND id = ?3",
        )?
        .execute(params![
            chat.run.as_str(),
            chat.person,
            to_column(id),
            to_column(charge.weighted_tokens),
            charge.cost_usd,
        ])?;
        Ok(())
    }

    /// Oldest first.
    pub fn side_exchanges(&self, chat: &SideChatKey) -> Result<Vec<SideChatRecord>, StoreError> {
        let conn = self.lock_reader()?;
        let mut stmt = conn.prepare_cached(
            "SELECT c.id, c.at, c.open, c.body, COALESCE(s.weighted_tokens, 0), s.cost_usd
             FROM side_chat c LEFT JOIN side_chat_spending s
               ON s.run_id = c.run_id AND s.person = c.person AND s.id = c.id
             WHERE c.run_id = ?1 AND c.person = ?2 ORDER BY c.id",
        )?;
        let rows = stmt.query_map([chat.run.as_str(), chat.person.as_str()], |row| {
            Ok(SideChatRecord {
                id: from_column(row.get(0)?),
                at: Timestamp::from_millis(row.get(1)?),
                open: row.get(2)?,
                body: row.get(3)?,
                charge: SideChatCharge {
                    weighted_tokens: from_column(row.get(4)?),
                    cost_usd: row.get(5)?,
                },
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn open_side_chats(&self, run: &RunId) -> Result<Vec<SideChatKey>, StoreError> {
        let conn = self.lock_reader()?;
        let mut stmt = conn.prepare_cached(
            "SELECT person FROM side_chat WHERE run_id = ?1 AND open ORDER BY person",
        )?;
        let rows = stmt.query_map([run.as_str()], |row| {
            Ok(SideChatKey {
                run: run.clone(),
                person: row.get(0)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Oldest first, over every run.
    pub fn side_chat_charges(
        &self,
        person: &str,
        day_start: Timestamp,
    ) -> Result<Vec<(Timestamp, u64)>, StoreError> {
        let conn = self.lock_reader()?;
        let mut stmt = conn.prepare_cached(
            "SELECT at, weighted_tokens FROM side_chat_spending
             WHERE person = ?1 AND at >= ?2 ORDER BY at, run_id, id",
        )?;
        let rows = stmt.query_map(params![person, day_start.as_millis()], |row| {
            Ok((
                Timestamp::from_millis(row.get(0)?),
                from_column(row.get(1)?),
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Whether `ledger` is the gateway id of an exchange still being answered.
    pub fn side_ledger_is_open(
        &self,
        ledger: &RunId,
        lost_before: Timestamp,
    ) -> Result<bool, StoreError> {
        let conn = self.lock_reader()?;
        let mut stmt = conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM side_chat WHERE ledger = ?1 AND open AND at >= ?2)",
        )?;
        Ok(
            stmt.query_row(params![ledger.as_str(), lost_before.as_millis()], |r| {
                r.get(0)
            })?,
        )
    }
}
