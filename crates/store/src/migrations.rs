//! Numbered forward-only SQLite schema migrations with `VACUUM INTO` backups.
//!
//! A binary older than the database's `meta.schema_version` refuses to start
//! rather than corrupting newer tables.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use crate::traits::StoreError;

/// Current SQLite schema version supported by this build.
pub const SCHEMA_VERSION: u32 = 4;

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

/// Applies pending forward migrations inside a transaction, taking a `VACUUM INTO`
/// backup before upgrading an existing on-disk database.
pub fn migrate(conn: &mut Connection, db_path: Option<&Path>) -> Result<(), StoreError> {
    let current = read_schema_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    if current == SCHEMA_VERSION {
        return Ok(());
    }

    if current > 0 {
        if let Some(path) = db_path {
            let backup_path = path.with_extension(format!("pre-migrate-v{current}.db"));
            if backup_path.exists() {
                std::fs::remove_file(&backup_path)?;
            }
            conn.execute("VACUUM INTO ?1", [backup_path.to_string_lossy().as_ref()])?;
        }
    }

    let tx = conn.transaction()?;
    if current < 1 {
        tx.execute_batch(MIGRATION_1_SQL)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('created_by', ?1)
             ON CONFLICT(key) DO NOTHING",
            [env!("CARGO_PKG_VERSION")],
        )?;
    }
    if current < 2 {
        tx.execute_batch(MIGRATION_2_SQL)?;
    }
    if current < 3 {
        tx.execute_batch(MIGRATION_3_SQL)?;
    }
    if current < 4 {
        tx.execute_batch(MIGRATION_4_SQL)?;
    }
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SCHEMA_VERSION.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

/// Reads the stored `meta.schema_version`, returning `0` on a fresh database.
pub fn read_schema_version(conn: &Connection) -> Result<u32, StoreError> {
    let has_meta: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_meta {
        return Ok(0);
    }
    let val: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val.and_then(|s| s.parse::<u32>().ok()).unwrap_or(0))
}
