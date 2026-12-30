//! Checksummed forward-only PostgreSQL schema migrations with advisory-lock
//! serialization across concurrent Control Plane replicas.

use tokio_postgres::Client;

use crate::migrations::{
    migration_checksum_parts, DROP_ACTIVE_BRANCHES_SQL, HELD_TASKS_SQL, INCIDENTS_BY_WORK_SQL,
    INCIDENT_REQUESTS_SQL, PLACES_INDEX_SQL, PROJECTION_VERSION, REAL_SPEND_SQL,
    RUN_EXTERNAL_REFS_SQL, RUN_VOICE_SQL, SIDE_CHAT_SQL, WORKSPACE_EVENTS_SQL,
};
use crate::traits::StoreError;

/// Current PostgreSQL schema version supported by this build.
pub const POSTGRES_SCHEMA_VERSION: u32 = 13;

/// Advisory lock key serializing concurrent startup schema migrations across Control Plane pods.
pub(crate) const POSTGRES_MIGRATION_LOCK_KEY: i64 = 0x5955_4E54_415F_4D47;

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

const POSTGRES_MIGRATION_4_SQL: &str = r#"
ALTER TABLE run_snapshots ADD COLUMN IF NOT EXISTS snapshot_version INTEGER NOT NULL DEFAULT 0;

UPDATE runs r
SET
    reroutes = COALESCE((
        SELECT COUNT(*) FROM events e
        WHERE e.run_id = r.run_id AND e.kind = 'node_routed'
    ), 0),
    open_findings = COALESCE((
        SELECT COUNT(DISTINCT p.body_json->>'id')
        FROM events p
        WHERE p.run_id = r.run_id
          AND p.kind = 'finding_posted'
          AND p.body_json->>'id' IS NOT NULL
          AND NOT EXISTS (
              SELECT 1 FROM events c
              WHERE c.run_id = p.run_id
                AND c.seq > p.seq
                AND c.kind IN ('finding_withdrawn', 'finding_settled')
                AND c.body_json->>'id' = p.body_json->>'id'
          )
    ), 0),
    engine_faults = COALESCE((
        SELECT COUNT(*) FROM events e
        WHERE e.run_id = r.run_id AND e.kind = 'engine_fault'
    ), 0),
    untrusted_gated = EXISTS (
        SELECT 1 FROM events e
        WHERE e.run_id = r.run_id
          AND e.kind = 'decision_opened'
          AND e.body_json->>'node' = 'untrusted-entry'
    ),
    confined = COALESCE((
        SELECT NOT (COALESCE(e.body_json->'config'->>'sandbox_external', 'false') = 'true')
        FROM events e
        WHERE e.run_id = r.run_id AND e.kind = 'run_created'
        ORDER BY e.seq ASC LIMIT 1
    ), TRUE),
    weighted_tokens = COALESCE((
        SELECT SUM(
            CASE
                WHEN (e.body_json->'usage'->>'weighted_tokens') ~ '^[0-9]+$'
                THEN (e.body_json->'usage'->>'weighted_tokens')::bigint
                ELSE 0
            END
        )
        FROM events e
        WHERE e.run_id = r.run_id AND e.kind = 'turn_finished'
    ), 0),
    cache_read_tokens = COALESCE((
        SELECT SUM(
            CASE
                WHEN (e.body_json->'usage'->>'cache_read') ~ '^[0-9]+$'
                THEN (e.body_json->'usage'->>'cache_read')::bigint
                ELSE 0
            END
        )
        FROM events e
        WHERE e.run_id = r.run_id AND e.kind = 'turn_finished'
    ), 0)
WHERE EXISTS (SELECT 1 FROM events e WHERE e.run_id = r.run_id);
"#;

const POSTGRES_MIGRATION_5_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS opened_places (
    actor_key TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    place TEXT NOT NULL,
    opened_at_ms BIGINT NOT NULL,
    PRIMARY KEY (actor_key, decision_id, place)
);

CREATE INDEX IF NOT EXISTS idx_opened_places_run_id
    ON opened_places(run_id);

CREATE INDEX IF NOT EXISTS idx_opened_places_decision_id
    ON opened_places(decision_id);

CREATE TABLE IF NOT EXISTS web_sessions (
    session_hash TEXT PRIMARY KEY,
    auth_json TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    last_active_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_web_sessions_expires_at
    ON web_sessions(expires_at_ms);

CREATE TABLE IF NOT EXISTS oidc_pending_logins (
    state_hash TEXT PRIMARY KEY,
    code_verifier TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    next_path TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oidc_pending_logins_expires_at
    ON oidc_pending_logins(expires_at_ms);

CREATE TABLE IF NOT EXISTS gateway_run_usage (
    run_id TEXT PRIMARY KEY,
    weighted_tokens BIGINT NOT NULL DEFAULT 0,
    updated_at_ms BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS rate_limit_windows (
    actor_key TEXT NOT NULL,
    window_minute BIGINT NOT NULL,
    request_count BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (actor_key, window_minute)
);

CREATE INDEX IF NOT EXISTS idx_rate_limit_windows_minute
    ON rate_limit_windows(window_minute);

CREATE TABLE IF NOT EXISTS workflow_draft_prs (
    project_id TEXT NOT NULL,
    workflow_name TEXT NOT NULL,
    branch_name TEXT NOT NULL,
    pr_number BIGINT NOT NULL,
    revision TEXT NOT NULL DEFAULT '',
    head_sha TEXT NOT NULL DEFAULT '',
    pending_head_sha TEXT NOT NULL DEFAULT '',
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (project_id, workflow_name)
);

CREATE TABLE IF NOT EXISTS merge_queue_reconcile_locks (
    project_id TEXT PRIMARY KEY,
    holder_id TEXT NOT NULL,
    expires_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_object_refs_digest
    ON object_refs(digest);

ALTER TABLE worker_leases ADD COLUMN IF NOT EXISTS last_heartbeat_ms BIGINT NOT NULL DEFAULT 0;
ALTER TABLE schedules ADD COLUMN IF NOT EXISTS generation BIGINT NOT NULL DEFAULT 1;
ALTER TABLE schedule_queue ADD COLUMN IF NOT EXISTS project_id TEXT NOT NULL DEFAULT 'default';
ALTER TABLE schedule_queue ADD COLUMN IF NOT EXISTS schedule_generation BIGINT NOT NULL DEFAULT 0;

UPDATE schedule_queue
SET project_id = 'default', schedule_generation = 1
WHERE schedule_generation = 0
  AND NOT EXISTS (SELECT 1 FROM projects WHERE project_id != 'default')
  AND NOT EXISTS (SELECT 1 FROM schedules WHERE project_id != 'default')
  AND EXISTS (
      SELECT 1 FROM schedules
      WHERE schedules.id = schedule_queue.schedule_name
        AND schedules.project_id = 'default'
  );

UPDATE incidents
SET fingerprint = 'proj:' || COALESCE(
    NULLIF(NULLIF((SELECT rs.project_id FROM run_starters rs WHERE rs.run_id = incidents.active_run_id), ''), '01J00000000000000000000000'),
    'default'
) || ':' || fingerprint
WHERE fingerprint NOT LIKE 'proj:%'
  AND active_run_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM run_starters rs WHERE rs.run_id = incidents.active_run_id)
  AND NOT EXISTS (
      SELECT 1 FROM incidents i2
      WHERE i2.fingerprint = 'proj:' || COALESCE(
          NULLIF(NULLIF((SELECT rs.project_id FROM run_starters rs WHERE rs.run_id = incidents.active_run_id), ''), '01J00000000000000000000000'),
          'default'
      ) || ':' || incidents.fingerprint
  );
"#;

const POSTGRES_MIGRATION_6_SQL: &str =
    "ALTER TABLE gateway_run_usage ADD COLUMN reserved_tokens BIGINT NOT NULL DEFAULT 0;";

/// An older schema marker can come back over the table of today, whose rows stay as they are.
const UNLESS_INCIDENTS_ARE_KEPT_BY_WORK_SQL: &str = "DO $$ BEGIN IF NOT EXISTS (
    SELECT 1 FROM information_schema.columns
    WHERE table_schema = current_schema() AND table_name = 'incidents' AND column_name = 'workflow'
) THEN
";

/// The same for the tables that hold what was spent. The columns of the old units say that they are
/// not there yet.
const UNLESS_REAL_SPEND_IS_KEPT_SQL: &str = "DO $$ BEGIN IF EXISTS (
    SELECT 1 FROM information_schema.columns
    WHERE table_schema = current_schema() AND table_name = 'runs' AND column_name = 'weighted_tokens'
) THEN
";

/// The columns start at zero. The log has the visits of each run, and the rebuild of the
/// projections writes them.
const REPEAT_VISITS_SQL: &str = r#"
ALTER TABLE runs ADD COLUMN IF NOT EXISTS repeat_visits_after_failure BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS repeat_visits_sent_back BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs DROP COLUMN IF EXISTS reroutes;
"#;

/// How each run goes on. An older schema marker can come back over the tables of today.
const HOW_A_RUN_GOES_ON_SQL: &str = "
ALTER TABLE runs ADD COLUMN IF NOT EXISTS holds_place BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE runs SET holds_place = TRUE WHERE status = 'running';";

/// Every schema change by its version, in the order they apply. The parts of each one run as one
/// batch.
pub const POSTGRES_MIGRATIONS: &[(u32, &[&str])] = &[
    (1, &[POSTGRES_MIGRATION_1_SQL]),
    (2, &[POSTGRES_MIGRATION_2_SQL]),
    (3, &[POSTGRES_MIGRATION_3_SQL]),
    (4, &[POSTGRES_MIGRATION_4_SQL]),
    (5, &[POSTGRES_MIGRATION_5_SQL]),
    (6, &[POSTGRES_MIGRATION_6_SQL]),
    (7, &[WORKSPACE_EVENTS_SQL]),
    (8, &[RUN_VOICE_SQL]),
    (9, &[SIDE_CHAT_SQL]),
    (
        10,
        &[
            UNLESS_INCIDENTS_ARE_KEPT_BY_WORK_SQL,
            INCIDENTS_BY_WORK_SQL,
            "\nEND IF; END $$;",
            INCIDENT_REQUESTS_SQL,
            RUN_EXTERNAL_REFS_SQL,
            DROP_ACTIVE_BRANCHES_SQL,
        ],
    ),
    (
        11,
        &[
            UNLESS_REAL_SPEND_IS_KEPT_SQL,
            REAL_SPEND_SQL,
            "\nEND IF; END $$;",
        ],
    ),
    (12, &[REPEAT_VISITS_SQL]),
    (
        13,
        &[HELD_TASKS_SQL, HOW_A_RUN_GOES_ON_SQL, PLACES_INDEX_SQL],
    ),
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

/// Applies all pending forward PostgreSQL migrations inside `schema` under an
/// advisory lock so concurrent Control Plane replicas converge safely.
///
/// Rolling-upgrade projection safety:
/// - `projection_version 0 -> 1` runs only a non-destructive additive `run_starters` backfill.
/// - Any `0 < projection_version < PROJECTION_VERSION` ALWAYS returns [`StoreError::MaintenanceRequired`]
///   regardless of event count so replicas never run destructive `DELETE` during rolling deploys.
pub async fn migrate_postgres(client: &mut Client, schema: &str) -> Result<(), StoreError> {
    migrate_postgres_with_options(client, schema, PROJECTION_VERSION, false).await
}

/// Read-only inspection summary for a PostgreSQL control store schema.
#[derive(Debug, Clone)]
pub struct PostgresInspectionReport {
    pub schema_version: u32,
    pub projection_version: u32,
    pub event_count: u64,
    pub pending_schema_upgrade: bool,
    pub pending_projection_rebuild: bool,
}

/// Inspects a PostgreSQL control store schema read-only without running DDL or mutations.
pub async fn inspect_postgres_migrations(
    client: &mut Client,
    schema: &str,
) -> Result<PostgresInspectionReport, StoreError> {
    validate_pg_schema(schema)?;
    let schema_exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM information_schema.schemata WHERE schema_name = $1)",
            &[&schema],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?
        .get(0);
    if !schema_exists {
        return Ok(PostgresInspectionReport {
            schema_version: 0,
            projection_version: 0,
            event_count: 0,
            pending_schema_upgrade: true,
            pending_projection_rebuild: false,
        });
    }
    if schema != "public" {
        client
            .batch_execute(&format!("SET search_path TO {schema};"))
            .await
            .map_err(|e| StoreError::Postgres(format!("cannot select schema `{schema}`: {e}")))?;
    }

    let (current_version, projection_version) =
        read_pg_versions_and_verify_checksums(client, schema).await?;
    if projection_version > PROJECTION_VERSION {
        return Err(StoreError::NewerDatabase {
            found: projection_version,
            supported: PROJECTION_VERSION,
        });
    }
    let has_events: bool = client
        .query_one(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'events'
            )",
            &[&schema],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?
        .get(0);
    let event_count: u64 = if has_events {
        let raw: i64 = client
            .query_one("SELECT COUNT(*) FROM events", &[])
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?
            .get(0);
        u64::try_from(raw).unwrap_or(0)
    } else {
        0
    };

    Ok(PostgresInspectionReport {
        schema_version: current_version,
        projection_version,
        event_count,
        pending_schema_upgrade: current_version < POSTGRES_SCHEMA_VERSION,
        pending_projection_rebuild: projection_version > 0
            && projection_version < PROJECTION_VERSION,
    })
}

pub(crate) async fn migrate_postgres_with_options(
    client: &mut Client,
    schema: &str,
    target_projection_version: u32,
    allow_pending_projection_rebuild: bool,
) -> Result<(), StoreError> {
    validate_pg_schema(schema)?;
    client
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&POSTGRES_MIGRATION_LOCK_KEY],
        )
        .await
        .map_err(|e| StoreError::Postgres(format!("failed to acquire migration lock: {e}")))?;

    let result = apply_migrations_locked(
        client,
        schema,
        target_projection_version,
        allow_pending_projection_rebuild,
    )
    .await;

    // best-effort: always release session migration advisory lock even on error.
    let _ = client
        .execute(
            "SELECT pg_advisory_unlock($1)",
            &[&POSTGRES_MIGRATION_LOCK_KEY],
        )
        .await;

    result
}

async fn read_pg_versions_and_verify_checksums(
    client: &Client,
    schema: &str,
) -> Result<(u32, u32), StoreError> {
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

    let (current_version, projection_version): (u32, u32) = if has_meta {
        let sv_row = client
            .query_opt("SELECT value FROM meta WHERE key = 'schema_version'", &[])
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        let sv = sv_row
            .and_then(|r| r.get::<_, String>(0).parse::<u32>().ok())
            .unwrap_or(0);
        let pv_row = client
            .query_opt(
                "SELECT value FROM meta WHERE key = 'projection_version'",
                &[],
            )
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        let pv = pv_row
            .and_then(|r| r.get::<_, String>(0).parse::<u32>().ok())
            .unwrap_or(0);
        (sv, pv)
    } else {
        (0, 0)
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
            if let Some((_, parts)) = POSTGRES_MIGRATIONS.iter().find(|(v, _)| *v == ver) {
                let expected = migration_checksum_parts(parts);
                if stored_sum != expected {
                    return Err(StoreError::ChecksumMismatch {
                        migration: usize::try_from(ver).unwrap_or(0),
                        expected,
                        found: stored_sum,
                    });
                }
            }
        }
    }

    Ok((current_version, projection_version))
}

pub(crate) async fn apply_migrations_locked(
    client: &mut Client,
    schema: &str,
    target_projection_version: u32,
    allow_pending_projection_rebuild: bool,
) -> Result<(), StoreError> {
    if schema != "public" {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {schema}; SET search_path TO {schema};"
            ))
            .await
            .map_err(|e| StoreError::Postgres(format!("cannot prepare schema `{schema}`: {e}")))?;
    }

    let (current_version, projection_version) =
        read_pg_versions_and_verify_checksums(client, schema).await?;
    if projection_version > PROJECTION_VERSION {
        return Err(StoreError::NewerDatabase {
            found: projection_version,
            supported: PROJECTION_VERSION,
        });
    }

    if projection_version > 0 && !allow_pending_projection_rebuild {
        // Servers of the earlier release may still write the schema as it is, so one that will
        // not serve leaves it alone.
        refuse_pending_rebuild(client, projection_version, target_projection_version).await?;
    }

    let now_ms = jiff::Timestamp::now().as_millisecond();
    for &(version, parts) in POSTGRES_MIGRATIONS {
        if version <= current_version {
            continue;
        }
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        tx.batch_execute(&parts.concat()).await.map_err(|e| {
            StoreError::Migration(format!("postgres migration {version} failed: {e}"))
        })?;
        if version == 4 {
            // Malformed-JSON-safe `audit.allowed` backfill parsed via `serde_json` in Rust
            // rather than casting untrusted TEXT `detail_json` to `jsonb`.
            let audit_rows = tx
                .query(
                    "SELECT id, detail_json FROM audit WHERE allowed = TRUE",
                    &[],
                )
                .await
                .map_err(|e| StoreError::Postgres(e.to_string()))?;
            for row in audit_rows {
                let id: i64 = row.get(0);
                let detail_json: String = row.get(1);
                let is_denied = serde_json::from_str::<serde_json::Value>(&detail_json)
                    .ok()
                    .and_then(|v| v.get("allowed").and_then(serde_json::Value::as_bool))
                    == Some(false);
                if is_denied {
                    tx.execute("UPDATE audit SET allowed = FALSE WHERE id = $1", &[&id])
                        .await
                        .map_err(|e| StoreError::Postgres(e.to_string()))?;
                }
            }
        }
        let checksum = migration_checksum_parts(parts);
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

    let mut projection_version = projection_version;
    if projection_version > target_projection_version {
        return Err(StoreError::NewerDatabase {
            found: projection_version,
            supported: target_projection_version,
        });
    }
    if projection_version == 0 {
        // Non-destructive additive backfill ONLY (zero destructive DELETE on replica connect).
        // If `events` is empty (brand-new schema), stamp `target_projection_version` directly so
        // empty databases never require maintenance when `target_projection_version > 1`.
        let tx = client
            .transaction()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        let event_count: i64 = tx
            .query_one("SELECT COUNT(*) FROM events", &[])
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?
            .get(0);
        tx.execute(
            "INSERT INTO run_starters (run_id, actor_id, project_id, created_at_ms)
             SELECT
                 run_id,
                 COALESCE(NULLIF(actor_json->>'id', ''), 'engine'),
                 COALESCE(NULLIF(BTRIM(body_json->>'spend_project'), ''), 'default'),
                 at_ms
             FROM events
             WHERE kind = 'run_created'
             ON CONFLICT (run_id) DO NOTHING",
            &[],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?;
        let stamped = if event_count == 0 {
            target_projection_version
        } else {
            1
        };
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('projection_version', $1)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&stamped.to_string()],
        )
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| StoreError::Postgres(e.to_string()))?;
        projection_version = stamped;
    }
    if !allow_pending_projection_rebuild {
        refuse_pending_rebuild(client, projection_version, target_projection_version).await?;
    }

    Ok(())
}

/// Only an operator rebuilds the projections of a server that other replicas share.
async fn refuse_pending_rebuild(
    client: &Client,
    projection_version: u32,
    target_projection_version: u32,
) -> Result<(), StoreError> {
    if projection_version >= target_projection_version {
        return Ok(());
    }
    let raw_events: i64 = client
        .query_one("SELECT COUNT(*) FROM events", &[])
        .await
        .map_err(|e| StoreError::Postgres(e.to_string()))?
        .get(0);
    Err(StoreError::MaintenanceRequired {
        reason: format!(
            "PostgreSQL projection version {projection_version} requires explicit operator rebuild to version {target_projection_version}; run `yunta migrate --apply --postgres-url <DSN>` during a maintenance window"
        ),
        pending_rebuild_events: u64::try_from(raw_events).unwrap_or(0),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn locked_postgres_migration_checksums_never_mutate() {
        let expected = [
            (
                1u32,
                "a0c9002757f6a8f3b0aa8f023051f12223bcebc5ce95e63a74bfc75b227d35b5",
            ),
            (
                2u32,
                "3b797fbb6fc63033349b037c3e9e0c1b8ee2302996b2977cc51b116821e219f0",
            ),
            (
                3u32,
                "17e46138d2d92b0fe830fcbd9fb3ef619fad0c7f2d86fbf1c1baddb4afb9db5a",
            ),
            (
                4u32,
                "92b39315565d8f9b4e118f9c834b4c98e9b23c1ef3a87380e9cd0d2183028ac2",
            ),
            (
                5u32,
                "01ebe1059c6e45b46b57119a77a613143bf1425dd84780418db714f57bfb302c",
            ),
            (
                6u32,
                "99434cf20a1c9871cbc67d9a2a3a5dbc9a678e367af4bb8550743ae3ca944d0d",
            ),
            (
                7u32,
                "668d719194f81f67ed317403eeed9a6a61d1657829a4e8ffea663fb9f228a7c1",
            ),
            (
                8u32,
                "251ae1c27cfd9c7f2ef4ffec16c6dca8f71c8393e515e07831e7314e601ad567",
            ),
            (
                9u32,
                "8e1f4206a6b735c7104ebc2a71d11fee702187d356e60526e0a446b7ee4cc7ec",
            ),
            (
                10u32,
                "9d8abcf94eb225212eeb6f0175cb273993bf17c1b1eb910b026a4b3b553965a3",
            ),
            (
                11u32,
                "1a188c8d58ec4ed9cbed9f7f95275186953db7561f5e9e82a9b2274dfe73c1fc",
            ),
            (
                12u32,
                "e2d041ad27366a0b73246872fc51b65c169218d6e9f36ceb3ab2043909d41c26",
            ),
            (
                13u32,
                "a1970378ff70ed0414881cb151ca2cd5cd8e787a75f1f1d71ba020a288957d16",
            ),
        ];
        assert_eq!(POSTGRES_MIGRATIONS.len(), expected.len());
        assert_eq!(
            expected.len(),
            usize::try_from(POSTGRES_SCHEMA_VERSION).unwrap()
        );
        for (&(ver, parts), &(exp_ver, exp_sum)) in POSTGRES_MIGRATIONS.iter().zip(expected.iter())
        {
            assert_eq!(ver, exp_ver);
            assert_eq!(
                migration_checksum_parts(parts),
                exp_sum,
                "PostgreSQL migration {ver} checksum changed; shipped migrations are immutable"
            );
        }
    }

    #[test]
    fn postgres_projection_bump_always_requires_maintenance_even_for_small_event_counts() {
        let Ok(dsn) = std::env::var("YUNTA_TEST_POSTGRES_URL") else {
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let schema = format!(
            "yunta_test_pg_proj_{}",
            jiff::Timestamp::now().as_millisecond()
        );
        rt.block_on(async move {
            let (mut client, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(async move {
                // best-effort: background connection driver for unit test.
                let _ = conn.await;
            });
            // 0 -> 1 additive backfill succeeds without destructive rebuild.
            migrate_postgres_with_options(&mut client, &schema, 1, false)
                .await
                .expect("0 -> 1 additive backfill must succeed");
            // 1 -> 2 MUST return MaintenanceRequired even with 0 events (rolling-upgrade safety).
            let err = migrate_postgres_with_options(&mut client, &schema, 2, false)
                .await
                .unwrap_err();
            assert!(
                matches!(err, StoreError::MaintenanceRequired { .. }),
                "expected MaintenanceRequired on Postgres projection bump, got {err:?}"
            );
            // Admin option bypasses the replica guard cleanly.
            migrate_postgres_with_options(&mut client, &schema, 2, true)
                .await
                .expect("admin migration must succeed");
            // best-effort: clean up ephemeral test schema.
            let _ = client
                .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE;"))
                .await;
        });
    }
}
