//! PostgreSQL persistence for what people asked about a run on the side.

use yunta_domain::id::{RunId, Timestamp};

use crate::postgres::{get_client, lock_run_xact, pg_err, PostgresStore};
use crate::side_chat::{
    drop_old_charges_sql, SideChatCharge, SideChatKey, SideChatOpening, SideChatRecord,
    SideQuestion,
};
use crate::traits::StoreError;
use crate::voice::{from_column, to_column};

impl PostgresStore {
    /// Records a question and charges its reservation, or says what stops it. One transaction,
    /// so two questions of one person never both pass a check only one of them fits.
    pub fn open_side_exchange(
        &self,
        question: &SideQuestion,
    ) -> Result<SideChatOpening, StoreError> {
        let pool = self.pool();
        let question = question.clone();
        self.block_on(async move {
            let run = question.chat.run.as_str();
            let person = question.chat.person.as_str();
            let limits = question.limits;
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            // Two questions of one person about two runs add up to one day. The person first and
            // the run second, always: the deletion of the run takes only the second.
            lock_run_xact(&tx, &format!("side_chat:{person}")).await?;
            lock_run_xact(&tx, run).await?;
            let run_exists: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM runs WHERE run_id = $1)",
                    &[&run],
                )
                .await
                .map_err(pg_err)?
                .get(0);
            if !run_exists {
                return Ok(SideChatOpening::RunGone);
            }
            let open_since: Option<i64> = tx
                .query_opt(
                    "SELECT at FROM side_chat WHERE run_id = $1 AND person = $2 AND open",
                    &[&run, &person],
                )
                .await
                .map_err(pg_err)?
                .map(|row| row.get(0));
            if open_since.is_some_and(|at| at >= limits.lost_before.as_millis()) {
                return Ok(SideChatOpening::Busy);
            }
            if let Some(ceiling) = limits.day_ceiling {
                let spent: i64 = tx
                    .query_one(
                        "SELECT COALESCE(SUM(weighted_tokens), 0)::BIGINT FROM side_chat_spending
                         WHERE person = $1 AND at >= $2",
                        &[&person, &limits.day_start.as_millis()],
                    )
                    .await
                    .map_err(pg_err)?
                    .get(0);
                if from_column(spent).saturating_add(question.reserved) > ceiling {
                    return Ok(SideChatOpening::OverCeiling);
                }
            }
            tx.execute(
                "UPDATE side_chat SET open = FALSE WHERE run_id = $1 AND person = $2 AND open",
                &[&run, &person],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                drop_old_charges_sql!("$1"),
                &[&limits.day_start.as_millis()],
            )
            .await
            .map_err(pg_err)?;
            let id: i64 = tx
                .query_one(
                    "SELECT COALESCE(MAX(id), 0) + 1 FROM side_chat
                     WHERE run_id = $1 AND person = $2",
                    &[&run, &person],
                )
                .await
                .map_err(pg_err)?
                .get(0);
            tx.execute(
                "INSERT INTO side_chat (run_id, person, id, at, open, body, ledger)
                 VALUES ($1, $2, $3, $4, TRUE, $5, $6)",
                &[
                    &run,
                    &person,
                    &id,
                    &question.at.as_millis(),
                    &question.body,
                    &question.ledger.as_str(),
                ],
            )
            .await
            .map_err(pg_err)?;
            tx.execute(
                "INSERT INTO side_chat_spending (run_id, person, id, at, weighted_tokens)
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &run,
                    &person,
                    &id,
                    &question.at.as_millis(),
                    &to_column(question.reserved),
                ],
            )
            .await
            .map_err(pg_err)?;
            tx.commit().await.map_err(pg_err)?;
            Ok(SideChatOpening::Opened(from_column(id)))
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
        let pool = self.pool();
        let (chat, body) = (chat.clone(), body.to_string());
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let write = client
                .prepare_cached(
                    "UPDATE side_chat SET body = $4, open = $5
                     WHERE run_id = $1 AND person = $2 AND id = $3 AND open AND at >= $6",
                )
                .await
                .map_err(pg_err)?;
            let written = client
                .execute(
                    &write,
                    &[
                        &chat.run.as_str(),
                        &chat.person,
                        &to_column(id),
                        &body,
                        &open,
                        &lost_before.as_millis(),
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(written == 1)
        })
    }

    /// Replaces the reservation of an exchange with what it cost, whatever came of its answer.
    pub fn charge_side_exchange(
        &self,
        chat: &SideChatKey,
        id: u64,
        charge: SideChatCharge,
    ) -> Result<(), StoreError> {
        let pool = self.pool();
        let chat = chat.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            client
                .execute(
                    "UPDATE side_chat_spending SET weighted_tokens = $4, cost_usd = $5
                     WHERE run_id = $1 AND person = $2 AND id = $3",
                    &[
                        &chat.run.as_str(),
                        &chat.person,
                        &to_column(id),
                        &to_column(charge.weighted_tokens),
                        &charge.cost_usd,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// The exchanges of one person about one run, oldest first.
    pub fn side_exchanges(&self, chat: &SideChatKey) -> Result<Vec<SideChatRecord>, StoreError> {
        let pool = self.pool();
        let chat = chat.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let read = client
                .prepare_cached(
                    "SELECT c.id, c.at, c.open, c.body, COALESCE(s.weighted_tokens, 0), s.cost_usd
                     FROM side_chat c LEFT JOIN side_chat_spending s
                       ON s.run_id = c.run_id AND s.person = c.person AND s.id = c.id
                     WHERE c.run_id = $1 AND c.person = $2 ORDER BY c.id",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&read, &[&chat.run.as_str(), &chat.person])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .iter()
                .map(|row| SideChatRecord {
                    id: from_column(row.get(0)),
                    at: Timestamp::from_millis(row.get(1)),
                    open: row.get(2),
                    body: row.get(3),
                    charge: SideChatCharge {
                        weighted_tokens: from_column(row.get(4)),
                        cost_usd: row.get(5),
                    },
                })
                .collect())
        })
    }

    /// The people with a question open about `run`.
    pub fn open_side_chats(&self, run: &RunId) -> Result<Vec<SideChatKey>, StoreError> {
        let pool = self.pool();
        let run = run.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = client
                .query(
                    "SELECT person FROM side_chat WHERE run_id = $1 AND open ORDER BY person",
                    &[&run.as_str()],
                )
                .await
                .map_err(pg_err)?;
            Ok(rows
                .iter()
                .map(|row| SideChatKey {
                    run: run.clone(),
                    person: row.get(0),
                })
                .collect())
        })
    }

    /// What `person` was charged since `day_start`, oldest first, over every run.
    pub fn side_chat_charges(
        &self,
        person: &str,
        day_start: Timestamp,
    ) -> Result<Vec<(Timestamp, u64)>, StoreError> {
        let pool = self.pool();
        let person = person.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let rows = client
                .query(
                    "SELECT at, weighted_tokens FROM side_chat_spending
                     WHERE person = $1 AND at >= $2 ORDER BY at, run_id, id",
                    &[&person, &day_start.as_millis()],
                )
                .await
                .map_err(pg_err)?;
            Ok(rows
                .iter()
                .map(|row| (Timestamp::from_millis(row.get(0)), from_column(row.get(1))))
                .collect())
        })
    }

    /// Whether `ledger` is the gateway id of an exchange still being answered.
    pub fn side_ledger_is_open(
        &self,
        ledger: &RunId,
        lost_before: Timestamp,
    ) -> Result<bool, StoreError> {
        let pool = self.pool();
        let ledger = ledger.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            Ok(client
                .query_one(
                    "SELECT EXISTS
                       (SELECT 1 FROM side_chat WHERE ledger = $1 AND open AND at >= $2)",
                    &[&ledger.as_str(), &lost_before.as_millis()],
                )
                .await
                .map_err(pg_err)?
                .get(0))
        })
    }
}
