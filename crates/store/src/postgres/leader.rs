//! Real PostgreSQL Active-Passive leader election backed by a dedicated pinned
//! session holding `pg_try_advisory_lock`.
//!
//! Because PostgreSQL session advisory locks are bound to the owning TCP
//! connection, a hard `SIGKILL` of the active Control Plane closes the socket
//! and releases the advisory lock immediately so a standby replica promotes
//! cleanly within milliseconds.

use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_postgres::Client;
use yunta_domain::cluster::{LeaderLease, LeaderRole};

use crate::postgres::{connect_dedicated_client, PostgresConfig};
use crate::traits::StoreError;

/// Default advisory lock key for Active-Passive Control Plane leader election (`"YUNTA_LD"`).
pub const DEFAULT_LEADER_ADVISORY_LOCK_KEY: i64 = 0x5955_4E54_415F_4C44;

/// Canonical PostgreSQL SQL statement acquiring the leader advisory lock without blocking.
pub const POSTGRES_TRY_LEADER_LOCK_SQL: &str = "SELECT pg_try_advisory_lock($1)";

struct PinnedSession {
    client: Client,
    driver: JoinHandle<()>,
    holds_lock: bool,
}

impl Drop for PinnedSession {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// PostgreSQL session-pinned leader elector executing real `pg_try_advisory_lock`.
pub struct PostgresLeaderElector {
    config: PostgresConfig,
    lock_key: i64,
    session: Mutex<Option<PinnedSession>>,
}

impl PostgresLeaderElector {
    /// Creates a new [`PostgresLeaderElector`] targeting `config` and `lock_key`.
    #[must_use]
    pub fn new(config: PostgresConfig, lock_key: i64) -> Self {
        Self {
            config,
            lock_key,
            session: Mutex::new(None),
        }
    }

    /// Creates a [`PostgresLeaderElector`] using [`DEFAULT_LEADER_ADVISORY_LOCK_KEY`].
    #[must_use]
    pub fn with_default_key(config: PostgresConfig) -> Self {
        Self::new(config, DEFAULT_LEADER_ADVISORY_LOCK_KEY)
    }

    /// Attempts non-blocking leader acquisition via `SELECT pg_try_advisory_lock($1)`.
    ///
    /// Keeps the owning PostgreSQL session pinned for as long as this replica
    /// remains active, atomically incrementing `leader_leases.term` on every
    /// transition from standby to active.
    pub async fn try_acquire(
        &self,
        leader_id: &str,
        internal_url: &str,
        now_ms: i64,
        lease_ttl_ms: i64,
    ) -> Result<(LeaderRole, LeaderLease), StoreError> {
        let mut guard = self.session.lock().await;
        let needs_reconnect = guard.as_ref().is_none_or(|sess| sess.client.is_closed());
        if needs_reconnect {
            let (client, driver) = connect_dedicated_client(&self.config).await?;
            *guard = Some(PinnedSession {
                client,
                driver,
                holds_lock: false,
            });
        }
        let Some(sess) = guard.as_mut() else {
            return Err(StoreError::Postgres(
                "leader session unexpectedly absent after connect".to_string(),
            ));
        };

        let acquired: bool = if sess.holds_lock {
            // Avoid calling pg_try_advisory_lock redundantly on a pinned session
            // that already holds the lock (which would increment its reentrant count);
            // probe liveness via SELECT 1 instead.
            match sess.client.query_one("SELECT 1", &[]).await {
                Ok(_) => true,
                Err(err) => {
                    *guard = None;
                    return Err(StoreError::Postgres(format!(
                        "leader session probe failed: {err}"
                    )));
                }
            }
        } else {
            match sess
                .client
                .query_one(POSTGRES_TRY_LEADER_LOCK_SQL, &[&self.lock_key])
                .await
            {
                Ok(row) => row.get(0),
                Err(err) => {
                    *guard = None;
                    return Err(StoreError::Postgres(format!(
                        "pg_try_advisory_lock failed: {err}"
                    )));
                }
            }
        };
        let expires_at_ms = now_ms.saturating_add(lease_ttl_ms);

        if acquired {
            let was_holding = sess.holds_lock;
            let lease_row = if was_holding {
                sess.client
                    .query_one(
                        "INSERT INTO leader_leases
                         (lock_key, leader_id, term, internal_url, acquired_at_ms, expires_at_ms)
                         VALUES ($1, $2, 1, $3, $4, $5)
                         ON CONFLICT (lock_key) DO UPDATE SET
                           leader_id = EXCLUDED.leader_id,
                           internal_url = EXCLUDED.internal_url,
                           expires_at_ms = EXCLUDED.expires_at_ms
                         RETURNING term, acquired_at_ms",
                        &[
                            &self.lock_key,
                            &leader_id,
                            &internal_url,
                            &now_ms,
                            &expires_at_ms,
                        ],
                    )
                    .await
            } else {
                sess.client
                    .query_one(
                        "INSERT INTO leader_leases
                         (lock_key, leader_id, term, internal_url, acquired_at_ms, expires_at_ms)
                         VALUES ($1, $2, 1, $3, $4, $5)
                         ON CONFLICT (lock_key) DO UPDATE SET
                           leader_id = EXCLUDED.leader_id,
                           term = leader_leases.term + 1,
                           internal_url = EXCLUDED.internal_url,
                           acquired_at_ms = EXCLUDED.acquired_at_ms,
                           expires_at_ms = EXCLUDED.expires_at_ms
                         RETURNING term, acquired_at_ms",
                        &[
                            &self.lock_key,
                            &leader_id,
                            &internal_url,
                            &now_ms,
                            &expires_at_ms,
                        ],
                    )
                    .await
            };
            let lease_row = match lease_row {
                Ok(r) => r,
                Err(err) => {
                    *guard = None;
                    return Err(StoreError::Postgres(format!(
                        "failed to update leader_leases: {err}"
                    )));
                }
            };
            sess.holds_lock = true;
            let term_i: i64 = lease_row.get(0);
            let acquired_at_ms: i64 = lease_row.get(1);
            let lease = LeaderLease {
                leader_id: leader_id.to_string(),
                term: u64::try_from(term_i).unwrap_or(1),
                internal_url: internal_url.to_string(),
                acquired_at_ms,
                expires_at_ms,
            };
            Ok((LeaderRole::Active, lease))
        } else {
            sess.holds_lock = false;
            let current = query_current_leader_on_client(&sess.client, self.lock_key).await?;
            let fallback = current.unwrap_or(LeaderLease {
                leader_id: "unknown".to_string(),
                term: 0,
                internal_url: String::new(),
                acquired_at_ms: now_ms,
                expires_at_ms: now_ms,
            });
            Ok((LeaderRole::Standby, fallback))
        }
    }

    /// Explicitly unlocks the PostgreSQL advisory lock and closes the pinned leader session.
    pub async fn release(&self) -> Result<bool, StoreError> {
        let mut guard = self.session.lock().await;
        let Some(sess) = guard.take() else {
            return Ok(false);
        };
        let unlocked = if !sess.client.is_closed() && sess.holds_lock {
            sess.client
                .execute("SELECT pg_advisory_unlock_all()", &[])
                .await
                .is_ok()
        } else {
            false
        };
        sess.driver.abort();
        Ok(unlocked)
    }

    /// Reads the currently recorded [`LeaderLease`] metadata from PostgreSQL.
    pub async fn current_leader(&self) -> Result<Option<LeaderLease>, StoreError> {
        let mut guard = self.session.lock().await;
        if guard.as_ref().is_none_or(|sess| sess.client.is_closed()) {
            let (client, driver) = connect_dedicated_client(&self.config).await?;
            *guard = Some(PinnedSession {
                client,
                driver,
                holds_lock: false,
            });
        }
        let Some(sess) = guard.as_ref() else {
            return Ok(None);
        };
        query_current_leader_on_client(&sess.client, self.lock_key).await
    }
}

async fn query_current_leader_on_client(
    client: &Client,
    lock_key: i64,
) -> Result<Option<LeaderLease>, StoreError> {
    let row = client
        .query_opt(
            "SELECT leader_id, term, internal_url, acquired_at_ms, expires_at_ms
             FROM leader_leases WHERE lock_key = $1",
            &[&lock_key],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?;
    Ok(row.map(|r| {
        let term_i: i64 = r.get(1);
        LeaderLease {
            leader_id: r.get(0),
            term: u64::try_from(term_i).unwrap_or(0),
            internal_url: r.get(2),
            acquired_at_ms: r.get(3),
            expires_at_ms: r.get(4),
        }
    }))
}
