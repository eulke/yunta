//! PostgreSQL persistence for SHA-256 hashed bearer tokens and the separate
//! protocol command audit log.

use crate::postgres::{get_client, pg_err, PostgresStore};
use crate::server_state::{PersistedAuditRow, PersistedTokenRow};
use crate::traits::StoreError;

impl PostgresStore {
    /// Inserts a newly created hashed token record into `tokens`.
    pub fn insert_token(&self, row: &PersistedTokenRow) -> Result<(), StoreError> {
        let pool = self.pool();
        let r = row.clone();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "INSERT INTO tokens
                     (token_id, subject, purpose, expires_at_ms, hash_hex, role, project_id, revoked, used_once, local_person)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                )
                .await
                .map_err(pg_err)?;
            client
                .execute(
                    &stmt,
                    &[
                        &r.id,
                        &r.name,
                        &r.purpose,
                        &r.expires_at_ms,
                        &r.hash_hex,
                        &r.role,
                        &r.project,
                        &r.revoked,
                        &r.used_once,
                        &r.local_person,
                    ],
                )
                .await
                .map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists all persisted tokens ordered by `token_id ASC`.
    pub fn list_tokens(&self) -> Result<Vec<PersistedTokenRow>, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT token_id, subject, hash_hex, role, project_id, purpose, revoked, used_once, local_person, expires_at_ms
                     FROM tokens ORDER BY token_id ASC",
                )
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            Ok(rows.iter().map(map_pg_token_row).collect())
        })
    }

    /// Finds a persisted token by its SHA-256 `hash_hex`.
    pub fn find_token_by_hash(
        &self,
        hash_hex: &str,
    ) -> Result<Option<PersistedTokenRow>, StoreError> {
        let pool = self.pool();
        let hash = hash_hex.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT token_id, subject, hash_hex, role, project_id, purpose, revoked, used_once, local_person, expires_at_ms
                     FROM tokens WHERE hash_hex = $1",
                )
                .await
                .map_err(pg_err)?;
            let row = client.query_opt(&stmt, &[&hash]).await.map_err(pg_err)?;
            Ok(row.as_ref().map(map_pg_token_row))
        })
    }

    /// Marks token `id` revoked; returns `false` if missing.
    pub fn revoke_token(&self, id: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let tid = id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("UPDATE tokens SET revoked = TRUE WHERE token_id = $1")
                .await
                .map_err(pg_err)?;
            let changed = client.execute(&stmt, &[&tid]).await.map_err(pg_err)?;
            Ok(changed > 0)
        })
    }

    /// Atomically marks single-use token `id` spent; returns `false` if already spent, revoked, or missing.
    pub fn mark_token_used_once(&self, id: &str) -> Result<bool, StoreError> {
        let pool = self.pool();
        let tid = id.to_string();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "UPDATE tokens SET used_once = TRUE WHERE token_id = $1 AND used_once = FALSE AND revoked = FALSE",
                )
                .await
                .map_err(pg_err)?;
            let changed = client.execute(&stmt, &[&tid]).await.map_err(pg_err)?;
            Ok(changed > 0)
        })
    }

    /// Returns the highest numeric suffix across `tok-<N>` ids.
    pub fn max_token_seq(&self) -> Result<u64, StoreError> {
        let pool = self.pool();
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached("SELECT token_id FROM tokens")
                .await
                .map_err(pg_err)?;
            let rows = client.query(&stmt, &[]).await.map_err(pg_err)?;
            let mut max_n = 0u64;
            for row in rows {
                let id: String = row.get(0);
                if let Some(suffix) = id.strip_prefix("tok-") {
                    if let Ok(n) = suffix.parse::<u64>() {
                        max_n = max_n.max(n);
                    }
                }
            }
            Ok(max_n)
        })
    }

    /// Appends a batch of protocol audit records inside one PostgreSQL transaction.
    pub fn append_audit_batch(
        &self,
        rows: &[(i64, String, String, String)],
    ) -> Result<(), StoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let pool = self.pool();
        let owned = rows.to_vec();
        self.block_on(async move {
            let mut client = get_client(&pool).await?;
            let tx = client.transaction().await.map_err(pg_err)?;
            let stmt = tx
                .prepare_cached(
                    "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .await
                .map_err(pg_err)?;
            for (at_ms, actor_id, method, detail_json) in owned {
                let allowed = serde_json::from_str::<serde_json::Value>(&detail_json)
                    .ok()
                    .and_then(|v| v.get("allowed").and_then(serde_json::Value::as_bool))
                    .unwrap_or(true);
                tx.execute(&stmt, &[&at_ms, &actor_id, &method, &detail_json, &allowed])
                    .await
                    .map_err(pg_err)?;
            }
            tx.commit().await.map_err(pg_err)?;
            Ok(())
        })
    }

    /// Lists protocol audit records strictly after `since_seq` ordered by `id ASC`.
    pub fn list_audit_since(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<PersistedAuditRow>, StoreError> {
        let pool = self.pool();
        let since_i = i64::try_from(since_seq).unwrap_or(i64::MAX);
        let limit_i = i64::try_from(limit).unwrap_or(i64::MAX);
        self.block_on(async move {
            let client = get_client(&pool).await?;
            let stmt = client
                .prepare_cached(
                    "SELECT id, at_ms, actor_json, action, detail_json
                     FROM audit WHERE id > $1 ORDER BY id ASC LIMIT $2",
                )
                .await
                .map_err(pg_err)?;
            let rows = client
                .query(&stmt, &[&since_i, &limit_i])
                .await
                .map_err(pg_err)?;
            Ok(rows
                .into_iter()
                .map(|r| PersistedAuditRow {
                    seq: u64::try_from(r.get::<_, i64>(0)).unwrap_or(0),
                    at_ms: r.get(1),
                    actor_id: r.get(2),
                    method: r.get(3),
                    detail_json: r.get(4),
                })
                .collect())
        })
    }
}

fn map_pg_token_row(row: &tokio_postgres::Row) -> PersistedTokenRow {
    PersistedTokenRow {
        id: row.get(0),
        name: row.get(1),
        hash_hex: row.get(2),
        role: row.get(3),
        project: row.get(4),
        purpose: row.get(5),
        revoked: row.get(6),
        used_once: row.get(7),
        local_person: row.get(8),
        expires_at_ms: row.get(9),
    }
}
