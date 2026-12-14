//! Checksummed forward-only PostgreSQL schema migrations with advisory-lock
//! serialization across concurrent Control Plane replicas.

use sha2::{Digest as _, Sha256};
use tokio_postgres::Client;

use crate::traits::StoreError;

/// Current PostgreSQL schema version supported by this build.
pub const POSTGRES_SCHEMA_VERSION: u32 = 3;

/// Advisory lock key serializing concurrent startup schema migrations across Control Plane pods.
const POSTGRES_MIGRATION_LOCK_KEY: i64 = 0x5955_4E54_415F_4D47;

/// Maximum valid PostgreSQL identifier length in bytes (NAMEDATALEN - 1).
const MAX_PG_IDENT_LEN: usize = 63;

/// Canonical PostgreSQL schema DDL covering all Yunta Control Plane and factory tables.
pub const POSTGRES_MIGRATION_1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    checksum TEXT NOT NULL,
    applied_at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    run_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    actor_json JSONB NOT NULL,
    body_json JSONB NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_events_run_kind
    ON events(run_id, kind, seq DESC);

CREATE TABLE IF NOT EXISTS public_events (
    position BIGSERIAL PRIMARY KEY,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    run_id TEXT NOT NULL,
    body_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    workflow TEXT NOT NULL,
    status TEXT NOT NULL,
    outcome TEXT,
    last_seq BIGINT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_runs_status
    ON runs(status);

CREATE TABLE IF NOT EXISTS run_snapshots (
    run_id TEXT PRIMARY KEY,
    seq BIGINT NOT NULL,
    state_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS decisions (
    decision_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    node_path TEXT NOT NULL,
    opened_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT
);

CREATE INDEX IF NOT EXISTS idx_decisions_run
    ON decisions(run_id);

CREATE TABLE IF NOT EXISTS object_refs (
    owner_kind TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (owner_kind, owner_id, digest)
);

CREATE INDEX IF NOT EXISTS idx_object_refs_owner_digest
    ON object_refs(owner_id, digest);

CREATE TABLE IF NOT EXISTS outbox (
    id BIGSERIAL PRIMARY KEY,
    topic TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    webhook_name TEXT NOT NULL DEFAULT '',
    event_position BIGINT NOT NULL DEFAULT 0,
    next_attempt_at_ms BIGINT NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'pending',
    last_error TEXT
);

CREATE INDEX IF NOT EXISTS idx_outbox_due
    ON outbox(status, next_attempt_at_ms, id);

CREATE TABLE IF NOT EXISTS cursors (
    stream TEXT NOT NULL,
    reader TEXT NOT NULL,
    cursor BIGINT NOT NULL,
    PRIMARY KEY (stream, reader)
);

CREATE TABLE IF NOT EXISTS webhooks (
    name TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    secret TEXT NOT NULL,
    failed_deliveries BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    spec_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS schedule_firings (
    schedule_name TEXT NOT NULL,
    fire_at_ms BIGINT NOT NULL,
    run_id TEXT,
    status TEXT NOT NULL DEFAULT 'fired',
    PRIMARY KEY (schedule_name, fire_at_ms)
);

CREATE TABLE IF NOT EXISTS schedule_queue (
    id BIGSERIAL PRIMARY KEY,
    schedule_name TEXT NOT NULL,
    fire_at_ms BIGINT NOT NULL,
    queued_at_ms BIGINT NOT NULL,
    UNIQUE(schedule_name, fire_at_ms)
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
    expires_at_ms BIGINT,
    hash_hex TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL DEFAULT 'viewer',
    project_id TEXT,
    revoked BOOLEAN NOT NULL DEFAULT FALSE,
    used_once BOOLEAN NOT NULL DEFAULT FALSE,
    local_person BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE INDEX IF NOT EXISTS idx_tokens_hash
    ON tokens(hash_hex);

CREATE TABLE IF NOT EXISTS audit (
    id BIGSERIAL PRIMARY KEY,
    at_ms BIGINT NOT NULL,
    actor_json TEXT NOT NULL,
    action TEXT NOT NULL,
    detail_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS run_starters (
    run_id TEXT PRIMARY KEY,
    actor_id TEXT NOT NULL,
    project_id TEXT NOT NULL DEFAULT 'default',
    created_at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS policy_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    bundle_json TEXT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS spend_totals (
    project_id TEXT NOT NULL,
    bucket_kind TEXT NOT NULL,
    bucket_key TEXT NOT NULL,
    cents BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, bucket_kind, bucket_key)
);

CREATE TABLE IF NOT EXISTS incidents (
    fingerprint TEXT PRIMARY KEY,
    active_run_id TEXT,
    active_pr_number BIGINT,
    occurrence_count BIGINT NOT NULL DEFAULT 1,
    cooldown_until_ms BIGINT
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
    pr_number BIGINT NOT NULL,
    state TEXT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    body_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS merge_queue_events (
    id BIGSERIAL PRIMARY KEY,
    item_id TEXT NOT NULL,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tracked_prs (
    project_id TEXT NOT NULL,
    pr_number BIGINT NOT NULL,
    run_id TEXT NOT NULL,
    merged_at_ms BIGINT,
    branch_name TEXT NOT NULL DEFAULT '',
    head_sha TEXT NOT NULL DEFAULT '',
    merge_sha TEXT,
    PRIMARY KEY (project_id, pr_number)
);

CREATE TABLE IF NOT EXISTS flaky_tests (
    project_id TEXT NOT NULL,
    test_id TEXT NOT NULL,
    last_seen_ms BIGINT NOT NULL,
    quarantined BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (project_id, test_id)
);

CREATE TABLE IF NOT EXISTS learning_events (
    signal_seq BIGSERIAL PRIMARY KEY,
    at_ms BIGINT NOT NULL,
    kind TEXT NOT NULL,
    body_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS learning_proposals (
    proposal_id TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    cooldown_until_ms BIGINT,
    body_json JSONB NOT NULL
);

CREATE TABLE IF NOT EXISTS adoption_state (
    project_id TEXT NOT NULL,
    pack_ref TEXT NOT NULL,
    level INTEGER NOT NULL,
    PRIMARY KEY (project_id, pack_ref)
);

CREATE TABLE IF NOT EXISTS adoption_events (
    id BIGSERIAL PRIMARY KEY,
    project_id TEXT NOT NULL,
    pack_ref TEXT NOT NULL,
    at_ms BIGINT NOT NULL,
    level INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS adoption_clean_streak (
    project_id TEXT NOT NULL,
    pack_ref TEXT NOT NULL,
    consecutive_clean_prs INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, pack_ref)
);

CREATE TABLE IF NOT EXISTS deployment_events (
    id BIGSERIAL PRIMARY KEY,
    project_id TEXT NOT NULL,
    environment TEXT NOT NULL,
    merge_sha TEXT NOT NULL,
    outcome TEXT NOT NULL,
    recorded_at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS delegated_approvals (
    webhook_event_id TEXT PRIMARY KEY,
    at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS initiatives (
    initiative_id TEXT PRIMARY KEY,
    spec_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS initiative_events (
    id BIGSERIAL PRIMARY KEY,
    initiative_id TEXT NOT NULL,
    at_ms BIGINT NOT NULL,
    body_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS worker_nodes (
    worker_id TEXT PRIMARY KEY,
    capabilities_json TEXT NOT NULL,
    last_heartbeat_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS worker_leases (
    run_id TEXT PRIMARY KEY,
    worker_id TEXT NOT NULL,
    lease_epoch BIGINT NOT NULL,
    active BOOLEAN NOT NULL DEFAULT TRUE,
    source_bundle_digest TEXT,
    base_sha TEXT,
    work_spec_json TEXT,
    leased_at_ms BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS worker_queue (
    run_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    pool TEXT NOT NULL,
    priority TEXT NOT NULL,
    enqueued_at_ms BIGINT NOT NULL,
    is_merge_repair BOOLEAN NOT NULL DEFAULT FALSE,
    source_bundle_digest TEXT,
    base_sha TEXT,
    work_spec_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_worker_queue_pool
    ON worker_queue(pool, enqueued_at_ms);

CREATE TABLE IF NOT EXISTS leader_leases (
    lock_key BIGINT PRIMARY KEY,
    leader_id TEXT NOT NULL,
    term BIGINT NOT NULL,
    internal_url TEXT NOT NULL,
    acquired_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL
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

const POSTGRES_MIGRATION_2_SQL: &str = r#"
ALTER TABLE flaky_tests ADD COLUMN IF NOT EXISTS failures BIGINT NOT NULL DEFAULT 1;
ALTER TABLE flaky_tests ADD COLUMN IF NOT EXISTS total_runs BIGINT NOT NULL DEFAULT 1;
ALTER TABLE flaky_tests ADD COLUMN IF NOT EXISTS window_started_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS reroutes BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS open_findings BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS confined BOOLEAN NOT NULL DEFAULT TRUE;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS untrusted_gated BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS engine_faults BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS weighted_tokens BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS cache_read_tokens BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS estimated_cost_cents BIGINT NOT NULL DEFAULT 0;
ALTER TABLE audit ADD COLUMN IF NOT EXISTS allowed BOOLEAN NOT NULL DEFAULT TRUE;
CREATE INDEX IF NOT EXISTS idx_audit_allowed ON audit(allowed);
"#;

const POSTGRES_MIGRATION_3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS decision_runs (
    decision_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_decision_runs_run ON decision_runs(run_id);

INSERT INTO decision_runs (decision_id, run_id)
SELECT body_json->>'decision', run_id
FROM events
WHERE body_json->>'kind' = 'decision_opened'
  AND body_json->>'decision' IS NOT NULL
ON CONFLICT (decision_id) DO NOTHING;
"#;

const POSTGRES_MIGRATIONS: &[(u32, &str)] = &[
    (1, POSTGRES_MIGRATION_1_SQL),
    (2, POSTGRES_MIGRATION_2_SQL),
    (3, POSTGRES_MIGRATION_3_SQL),
];

/// Validates that `schema` is a safe unquoted PostgreSQL identifier (`[a-zA-Z_][a-zA-Z0-9_]*`).
pub fn validate_pg_schema(schema: &str) -> Result<(), StoreError> {
    if schema.is_empty() || schema.len() > MAX_PG_IDENT_LEN {
        return Err(StoreError::Migration(format!(
            "invalid PostgreSQL schema identifier `{schema}`"
        )));
    }
    let mut chars = schema.chars();
    let Some(first) = chars.next() else {
        return Err(StoreError::Migration(
            "PostgreSQL schema identifier cannot be empty".to_string(),
        ));
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(StoreError::Migration(format!(
            "PostgreSQL schema `{schema}` must start with an ASCII letter or underscore"
        )));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(StoreError::Migration(format!(
            "PostgreSQL schema `{schema}` contains invalid characters"
        )));
    }
    Ok(())
}

fn pg_checksum(sql: &str) -> String {
    const_hex::encode(Sha256::digest(sql.as_bytes()))
}

/// Applies all pending forward PostgreSQL migrations inside `schema` under an
/// advisory lock so concurrent Control Plane replicas converge safely.
pub async fn migrate_postgres(client: &mut Client, schema: &str) -> Result<(), StoreError> {
    validate_pg_schema(schema)?;
    client
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&POSTGRES_MIGRATION_LOCK_KEY],
        )
        .await
        .map_err(|e| StoreError::Postgres(format!("failed to acquire migration lock: {e}")))?;

    let result = apply_migrations_locked(client, schema).await;

    // best-effort: always release session migration advisory lock even on error.
    let _ = client
        .execute(
            "SELECT pg_advisory_unlock($1)",
            &[&POSTGRES_MIGRATION_LOCK_KEY],
        )
        .await;

    result
}

async fn apply_migrations_locked(client: &mut Client, schema: &str) -> Result<(), StoreError> {
    if schema != "public" {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {schema}; SET search_path TO {schema};"
            ))
            .await
            .map_err(|e| StoreError::Postgres(format!("cannot prepare schema `{schema}`: {e}")))?;
    }

    let has_meta: bool = client
        .query_one(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'meta'
            )",
            &[&schema],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?
        .get(0);

    let current_version: u32 = if has_meta {
        let row = client
            .query_opt("SELECT value FROM meta WHERE key = 'schema_version'", &[])
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        row.and_then(|r| r.get::<_, String>(0).parse::<u32>().ok())
            .unwrap_or(0)
    } else {
        0
    };

    if current_version > POSTGRES_SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: current_version,
            supported: POSTGRES_SCHEMA_VERSION,
        });
    }

    let has_mig_table: bool = client
        .query_one(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'schema_migrations'
            )",
            &[&schema],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?
        .get(0);

    if has_mig_table {
        let rows = client
            .query(
                "SELECT version, checksum FROM schema_migrations ORDER BY version ASC",
                &[],
            )
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        for row in rows {
            let ver_i: i32 = row.get(0);
            let stored_sum: String = row.get(1);
            let ver = u32::try_from(ver_i).unwrap_or(0);
            if ver > POSTGRES_SCHEMA_VERSION {
                return Err(StoreError::NewerDatabase {
                    found: ver,
                    supported: POSTGRES_SCHEMA_VERSION,
                });
            }
            if let Some((_, sql)) = POSTGRES_MIGRATIONS.iter().find(|(v, _)| *v == ver) {
                let expected = pg_checksum(sql);
                if stored_sum != expected {
                    return Err(StoreError::Migration(format!(
                        "postgres migration {ver} checksum mismatch: expected `{expected}`, found `{stored_sum}`"
                    )));
                }
            }
        }
    }

    let now_ms = jiff::Timestamp::now().as_millisecond();
    for &(version, sql) in POSTGRES_MIGRATIONS {
        if version <= current_version {
            continue;
        }
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        tx.batch_execute(sql).await.map_err(|e| {
            StoreError::Migration(format!("postgres migration {version} failed: {e}"))
        })?;
        let checksum = pg_checksum(sql);
        tx.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at_ms)
             VALUES ($1, $2, $3)
             ON CONFLICT (version) DO NOTHING",
            &[&i32::try_from(version).unwrap_or(1), &checksum, &now_ms],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('created_by', $1)
             ON CONFLICT (key) DO NOTHING",
            &[&env!("CARGO_PKG_VERSION")],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', $1)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&version.to_string()],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
    }

    Ok(())
}
