//! Checksummed forward-only SQLite schema migrations driven by
//! `rusqlite_migration` with `VACUUM INTO` backups.
//!
//! A binary older than the database's stored schema version refuses to start
//! rather than corrupting newer tables, and tampered migration SQL checksums
//! are rejected before opening.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use rusqlite_migration::{Migrations, M};
use sha2::{Digest as _, Sha256};

use crate::traits::StoreError;

/// Restrictive Unix permission mode (`0600`) applied to pre-migration SQLite backup files
/// because the database holds webhook signing secrets and bearer token hashes.
#[cfg(unix)]
const PRE_MIGRATE_BACKUP_MODE: u32 = 0o600;

/// Current SQLite schema version supported by this build (seven numbered forward migrations).
pub const SCHEMA_VERSION: u32 = 7;

const MIGRATION_1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    run_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    actor_json TEXT NOT NULL,
    body_json TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE TABLE IF NOT EXISTS public_events (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    run_id TEXT NOT NULL,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    workflow TEXT NOT NULL,
    status TEXT NOT NULL,
    outcome TEXT,
    last_seq INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS run_snapshots (
    run_id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    state_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS decisions (
    decision_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    node_path TEXT NOT NULL,
    opened_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS object_refs (
    owner_kind TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (owner_kind, owner_id, digest)
);

CREATE TABLE IF NOT EXISTS outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    topic TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS cursors (
    stream TEXT NOT NULL,
    reader TEXT NOT NULL,
    cursor INTEGER NOT NULL,
    PRIMARY KEY (stream, reader)
);

CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    spec_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS projects (
    project_id TEXT PRIMARY KEY,
    slug TEXT NOT NULL,
    origin TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
    token_id TEXT PRIMARY KEY,
    subject TEXT NOT NULL,
    purpose TEXT NOT NULL,
    expires_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms INTEGER NOT NULL,
    actor_json TEXT NOT NULL,
    action TEXT NOT NULL,
    detail_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS incidents (
    fingerprint TEXT PRIMARY KEY,
    active_run_id TEXT,
    active_pr_number INTEGER,
    occurrence_count INTEGER NOT NULL DEFAULT 1,
    cooldown_until_ms INTEGER
);

CREATE TABLE IF NOT EXISTS active_branches (
    project_id TEXT NOT NULL,
    branch_name TEXT NOT NULL,
    run_id TEXT NOT NULL,
    PRIMARY KEY (project_id, branch_name)
);

CREATE TABLE IF NOT EXISTS active_worktrees (
    worktree_rel_path TEXT PRIMARY KEY,
    run_id TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS identity_mappings (
    provider TEXT NOT NULL,
    external_account_id TEXT NOT NULL,
    oidc_subject TEXT NOT NULL,
    PRIMARY KEY (provider, external_account_id)
);

CREATE TABLE IF NOT EXISTS merge_queue_items (
    item_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    state TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS merge_queue_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tracked_prs (
    project_id TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    run_id TEXT NOT NULL,
    merged_at_ms INTEGER,
    PRIMARY KEY (project_id, pr_number)
);

CREATE TABLE IF NOT EXISTS flaky_tests (
    project_id TEXT NOT NULL,
    test_id TEXT NOT NULL,
    last_seen_ms INTEGER NOT NULL,
    quarantined INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, test_id)
);

CREATE TABLE IF NOT EXISTS learning_events (
    signal_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS learning_proposals (
    proposal_id TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    cooldown_until_ms INTEGER,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS adoption_state (
    project_id TEXT NOT NULL,
    pack_ref TEXT NOT NULL,
    level INTEGER NOT NULL,
    PRIMARY KEY (project_id, pack_ref)
);

CREATE TABLE IF NOT EXISTS adoption_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL,
    pack_ref TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    level INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS delegated_approvals (
    webhook_event_id TEXT PRIMARY KEY,
    at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS initiatives (
    initiative_id TEXT PRIMARY KEY,
    spec_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS initiative_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    initiative_id TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS worker_nodes (
    worker_id TEXT PRIMARY KEY,
    capabilities_json TEXT NOT NULL,
    last_heartbeat_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS worker_leases (
    run_id TEXT PRIMARY KEY,
    worker_id TEXT NOT NULL,
    lease_epoch INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS knowledge_index (
    canonical_source_key TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    doc_path TEXT NOT NULL,
    source_precedence INTEGER NOT NULL,
    content TEXT NOT NULL,
    PRIMARY KEY (canonical_source_key, commit_sha, doc_path)
);
"#;

const MIGRATION_2_SQL: &str = r#"
ALTER TABLE merge_queue_items ADD COLUMN body_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE tracked_prs ADD COLUMN branch_name TEXT NOT NULL DEFAULT '';
ALTER TABLE tracked_prs ADD COLUMN head_sha TEXT NOT NULL DEFAULT '';
ALTER TABLE tracked_prs ADD COLUMN merge_sha TEXT;
"#;

const MIGRATION_3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS deployment_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL,
    environment TEXT NOT NULL,
    merge_sha TEXT NOT NULL,
    outcome TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS adoption_clean_streak (
    project_id TEXT NOT NULL,
    pack_ref TEXT NOT NULL,
    consecutive_clean_prs INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, pack_ref)
);
"#;

const MIGRATION_4_SQL: &str = r#"
ALTER TABLE tokens ADD COLUMN hash_hex TEXT NOT NULL DEFAULT '';
ALTER TABLE tokens ADD COLUMN role TEXT NOT NULL DEFAULT 'viewer';
ALTER TABLE tokens ADD COLUMN project_id TEXT;
ALTER TABLE tokens ADD COLUMN revoked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tokens ADD COLUMN used_once INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tokens ADD COLUMN local_person INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS idx_tokens_hash ON tokens(hash_hex);

ALTER TABLE outbox ADD COLUMN webhook_name TEXT NOT NULL DEFAULT '';
ALTER TABLE outbox ADD COLUMN event_position INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outbox ADD COLUMN next_attempt_at_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outbox ADD COLUMN status TEXT NOT NULL DEFAULT 'pending';
ALTER TABLE outbox ADD COLUMN last_error TEXT;
CREATE INDEX IF NOT EXISTS idx_outbox_due ON outbox(status, next_attempt_at_ms, id);

CREATE TABLE IF NOT EXISTS webhooks (
    name TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    secret TEXT NOT NULL,
    failed_deliveries INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS schedule_firings (
    schedule_name TEXT NOT NULL,
    fire_at_ms INTEGER NOT NULL,
    run_id TEXT,
    status TEXT NOT NULL DEFAULT 'fired',
    PRIMARY KEY (schedule_name, fire_at_ms)
);

CREATE TABLE IF NOT EXISTS schedule_queue (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    schedule_name TEXT NOT NULL,
    fire_at_ms INTEGER NOT NULL,
    queued_at_ms INTEGER NOT NULL,
    UNIQUE(schedule_name, fire_at_ms)
);

CREATE TABLE IF NOT EXISTS run_starters (
    run_id TEXT PRIMARY KEY,
    actor_id TEXT NOT NULL,
    project_id TEXT NOT NULL DEFAULT 'default',
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS policy_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    bundle_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS spend_totals (
    project_id TEXT NOT NULL,
    bucket_kind TEXT NOT NULL,
    bucket_key TEXT NOT NULL,
    cents INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, bucket_kind, bucket_key)
);
"#;

const MIGRATION_5_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS worker_queue (
    run_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    pool TEXT NOT NULL,
    priority TEXT NOT NULL,
    enqueued_at_ms INTEGER NOT NULL,
    is_merge_repair INTEGER NOT NULL DEFAULT 0,
    source_bundle_digest TEXT,
    base_sha TEXT,
    work_spec_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_worker_queue_pool
    ON worker_queue(pool, enqueued_at_ms);

ALTER TABLE worker_leases ADD COLUMN active INTEGER NOT NULL DEFAULT 1;
ALTER TABLE worker_leases ADD COLUMN source_bundle_digest TEXT;
ALTER TABLE worker_leases ADD COLUMN base_sha TEXT;
ALTER TABLE worker_leases ADD COLUMN work_spec_json TEXT;
ALTER TABLE worker_leases ADD COLUMN leased_at_ms INTEGER NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS leader_leases (
    lock_key INTEGER PRIMARY KEY,
    leader_id TEXT NOT NULL,
    term INTEGER NOT NULL,
    internal_url TEXT NOT NULL,
    acquired_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);
"#;

const MIGRATION_6_SQL: &str = r#"
ALTER TABLE flaky_tests ADD COLUMN failures INTEGER NOT NULL DEFAULT 1;
ALTER TABLE flaky_tests ADD COLUMN total_runs INTEGER NOT NULL DEFAULT 1;
ALTER TABLE flaky_tests ADD COLUMN window_started_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN reroutes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN open_findings INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN confined INTEGER NOT NULL DEFAULT 1;
ALTER TABLE runs ADD COLUMN untrusted_gated INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN engine_faults INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN weighted_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN cache_read_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN estimated_cost_cents INTEGER NOT NULL DEFAULT 0;
ALTER TABLE audit ADD COLUMN allowed INTEGER NOT NULL DEFAULT 1;
CREATE INDEX IF NOT EXISTS idx_audit_allowed ON audit(allowed);
"#;

const MIGRATION_7_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS decision_runs (
    decision_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_decision_runs_run ON decision_runs(run_id);

CREATE TABLE IF NOT EXISTS run_open_findings (
    run_id TEXT NOT NULL,
    finding_id TEXT NOT NULL,
    PRIMARY KEY (run_id, finding_id)
);

INSERT OR IGNORE INTO decision_runs (decision_id, run_id)
SELECT json_extract(body_json, '$.decision'), run_id
FROM events
WHERE json_extract(body_json, '$.kind') = 'decision_opened'
  AND json_extract(body_json, '$.decision') IS NOT NULL;

INSERT OR IGNORE INTO run_open_findings (run_id, finding_id)
SELECT p.run_id, json_extract(p.body_json, '$.id')
FROM events p
WHERE json_extract(p.body_json, '$.kind') = 'finding_posted'
  AND json_extract(p.body_json, '$.id') IS NOT NULL
  AND NOT EXISTS (
      SELECT 1 FROM events c
      WHERE c.run_id = p.run_id
        AND c.seq > p.seq
        AND json_extract(c.body_json, '$.kind') IN ('finding_withdrawn', 'finding_settled')
        AND json_extract(c.body_json, '$.id') = json_extract(p.body_json, '$.id')
  );

UPDATE runs
SET open_findings = (
    SELECT COUNT(*)
    FROM run_open_findings rof
    WHERE rof.run_id = runs.run_id
);
"#;

const MIGRATION_SQLS: &[&str] = &[
    MIGRATION_1_SQL,
    MIGRATION_2_SQL,
    MIGRATION_3_SQL,
    MIGRATION_4_SQL,
    MIGRATION_5_SQL,
    MIGRATION_6_SQL,
    MIGRATION_7_SQL,
];

/// Returns the ordered forward-only SQLite [`Migrations`] bundle.
#[must_use]
pub fn sqlite_migrations() -> Migrations<'static> {
    Migrations::new(MIGRATION_SQLS.iter().map(|sql| M::up(sql)).collect())
}

fn migration_checksum(sql: &str) -> String {
    let digest = Sha256::digest(sql.as_bytes());
    const_hex::encode(digest)
}

/// Applies pending forward migrations via `rusqlite_migration`, verifying
/// recorded migration checksums and taking a `VACUUM INTO` backup before
/// upgrading an existing on-disk database.
pub fn migrate(conn: &mut Connection, db_path: Option<&Path>) -> Result<(), StoreError> {
    let meta_version = read_schema_version(conn)?;
    let user_version = read_user_version(conn)?;
    let current = meta_version.max(user_version);
    if current > SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }

    verify_recorded_checksums(conn, current)?;

    if current > 0 && user_version < current {
        conn.pragma_update(None, "user_version", current)?;
    }

    if current == SCHEMA_VERSION {
        record_migration_metadata(conn)?;
        return Ok(());
    }

    if current > 0 {
        if let Some(path) = db_path {
            let backup_path = path.with_extension(format!("pre-migrate-{current}.db"));
            if backup_path.exists() {
                std::fs::remove_file(&backup_path)?;
            }
            conn.execute("VACUUM INTO ?1", [backup_path.to_string_lossy().as_ref()])?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    &backup_path,
                    std::fs::Permissions::from_mode(PRE_MIGRATE_BACKUP_MODE),
                )?;
            }
        }
    }

    sqlite_migrations()
        .to_latest(conn)
        .map_err(|err| StoreError::Migration(err.to_string()))?;

    record_migration_metadata(conn)?;
    Ok(())
}

fn read_user_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(u32::try_from(raw).unwrap_or(0))
}

fn verify_recorded_checksums(conn: &Connection, applied_version: u32) -> Result<(), StoreError> {
    if applied_version == 0 || !has_meta_table(conn)? {
        return Ok(());
    }
    let applied = usize::try_from(applied_version).unwrap_or(0);
    for (idx, sql) in MIGRATION_SQLS.iter().take(applied).enumerate() {
        let num = idx + 1;
        let key = format!("migration_checksum_{num}");
        let stored: Option<String> = conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
            .query_row([&key], |row| row.get(0))
            .optional()?;
        if let Some(found) = stored {
            let expected = migration_checksum(sql);
            if found != expected {
                return Err(StoreError::Migration(format!(
                    "migration {num} checksum mismatch: expected `{expected}`, found `{found}`"
                )));
            }
        }
    }
    Ok(())
}

fn record_migration_metadata(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction()?;
    tx.prepare_cached(
        "INSERT INTO meta (key, value) VALUES ('created_by', ?1)
         ON CONFLICT(key) DO NOTHING",
    )?
    .execute([env!("CARGO_PKG_VERSION")])?;
    tx.prepare_cached(
        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute([SCHEMA_VERSION.to_string()])?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO NOTHING",
        )?;
        for (idx, sql) in MIGRATION_SQLS.iter().enumerate() {
            let key = format!("migration_checksum_{}", idx + 1);
            let sum = migration_checksum(sql);
            stmt.execute([key, sum])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn has_meta_table(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'")?
        .query_row([], |_| Ok(true))
        .optional()?
        .unwrap_or(false))
}

/// Reads the stored `meta.schema_version`, returning `0` on a fresh database.
pub fn read_schema_version(conn: &Connection) -> Result<u32, StoreError> {
    if !has_meta_table(conn)? {
        return Ok(0);
    }
    let val: Option<String> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = 'schema_version'")?
        .query_row([], |row| row.get(0))
        .optional()?;
    Ok(val.and_then(|s| s.parse::<u32>().ok()).unwrap_or(0))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn rusqlite_migration_bundle_validates_cleanly() {
        sqlite_migrations()
            .validate()
            .expect("all SQLite migrations must validate cleanly");
    }

    #[test]
    fn upgrades_prior_schema_4_without_user_version_and_writes_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("yunta.db");
        let mut conn = Connection::open(&db_path).expect("open");
        conn.execute_batch(MIGRATION_1_SQL).unwrap();
        conn.execute_batch(MIGRATION_2_SQL).unwrap();
        conn.execute_batch(MIGRATION_3_SQL).unwrap();
        conn.execute_batch(MIGRATION_4_SQL).unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', '4')",
            [],
        )
        .unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), 0);

        migrate(&mut conn, Some(&db_path)).expect("upgrade to schema 5");

        assert_eq!(read_user_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(read_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert!(db_path.with_extension("pre-migrate-4.db").is_file());

        // Re-running migrate on an already-current database is idempotent.
        migrate(&mut conn, Some(&db_path)).expect("idempotent migrate");
    }

    #[test]
    fn detects_tampered_migration_checksum() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, None).unwrap();
        conn.execute(
            "UPDATE meta SET value = 'deadbeef' WHERE key = 'migration_checksum_1'",
            [],
        )
        .unwrap();
        let err = migrate(&mut conn, None).unwrap_err();
        assert!(matches!(err, StoreError::Migration(msg) if msg.contains("checksum mismatch")));
    }

    #[test]
    fn rejects_newer_user_version_and_meta_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, None).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 2)
            .unwrap();
        let err = migrate(&mut conn, None).unwrap_err();
        assert!(matches!(
            err,
            StoreError::NewerDatabase { found, supported }
                if found == SCHEMA_VERSION + 2 && supported == SCHEMA_VERSION
        ));
    }

    #[test]
    fn migration_7_backfills_decision_runs_and_reconciles_open_findings() {
        let mut conn = Connection::open_in_memory().unwrap();
        for (idx, sql) in MIGRATION_SQLS.iter().take(6).enumerate() {
            let ver = i64::try_from(idx + 1).unwrap();
            conn.execute_batch(sql).unwrap();
            let digest = migration_checksum(sql);
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                [format!("migration_checksum_{ver}"), digest],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '6')",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 6i64).unwrap();

        // Seed a schema-6 run with stale `open_findings = 99`, one DecisionOpened,
        // two posted findings, duplicate FindingSettled on F-1, and F-2 still open.
        conn.execute(
            "INSERT INTO runs (run_id, workflow, status, last_seq, created_at_ms, updated_at_ms, project_id, open_findings)
             VALUES ('run-mig7', 'wf', 'waiting', 5, 1000, 1005, 'default', 99)",
            [],
        )
        .unwrap();
        for (seq, kind, body) in [
            (
                1i64,
                "decision_opened",
                r#"{"kind":"decision_opened","decision":"dec-mig7","node":"approve"}"#,
            ),
            (
                2,
                "finding_posted",
                r#"{"kind":"finding_posted","id":"F-1","severity":"major"}"#,
            ),
            (
                3,
                "finding_posted",
                r#"{"kind":"finding_posted","id":"F-2","severity":"major"}"#,
            ),
            (
                4,
                "finding_settled",
                r#"{"kind":"finding_settled","id":"F-1"}"#,
            ),
            (
                5,
                "finding_settled",
                r#"{"kind":"finding_settled","id":"F-1"}"#,
            ),
        ] {
            conn.execute(
                "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
                 VALUES ('run-mig7', ?1, 1000, ?2, '{}', ?3)",
                rusqlite::params![seq, kind, body],
            )
            .unwrap();
        }

        migrate(&mut conn, None).expect("upgrade schema 6 -> 7");

        let mapped_run: String = conn
            .query_row(
                "SELECT run_id FROM decision_runs WHERE decision_id = 'dec-mig7'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mapped_run, "run-mig7");

        let open_ids: Vec<String> = conn
            .prepare("SELECT finding_id FROM run_open_findings WHERE run_id = 'run-mig7'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(open_ids, vec!["F-2".to_string()]);

        let reconciled_count: i64 = conn
            .query_row(
                "SELECT open_findings FROM runs WHERE run_id = 'run-mig7'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            reconciled_count, 1,
            "migration 7 must reconcile runs.open_findings from run_open_findings"
        );
    }
}
