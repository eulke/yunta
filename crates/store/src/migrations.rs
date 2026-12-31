//! Checksummed forward-only SQLite schema migrations driven by
//! `rusqlite_migration`, physical schema contract verification, safe additive
//! drift repair, WAL-clean rollback, and `VACUUM INTO` backups.
//!
//! A binary older than the database's stored schema or projection version
//! refuses to start rather than corrupting newer tables, tampered migration
//! checksums fail closed before opening, and checksums are never sealed onto
//! structurally drifted databases.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use rusqlite_migration::{Migrations, M};
use sha2::{Digest as _, Sha256};
use yunta_domain::breakdown::counted;

use crate::traits::StoreError;

/// Restrictive Unix permission mode (`0600`) applied to pre-migration SQLite backup files
/// because the database holds webhook signing secrets and bearer token hashes.
#[cfg(unix)]
pub(crate) const PRE_MIGRATE_BACKUP_MODE: u32 = 0o600;

/// Owner-only Unix permission mode (`0700`) for private staging directories used while
/// running `VACUUM INTO` so backups are never briefly exposed under process umask.
#[cfg(unix)]
const PRIVATE_BACKUP_DIR_MODE: u32 = 0o700;

/// Current SQLite schema version supported by this build.
pub const SCHEMA_VERSION: u32 = 17;

/// Current derived-projection format version stored in `meta.projection_version`. Eight, because a
/// stored run snapshot says what each node does, also while its plan waits for a person or a day,
/// and which question holds a whole step. A store without them must be rebuilt from the log, or a
/// run would forget what it waits for.
pub const PROJECTION_VERSION: u32 = 8;

/// Maximum event rows automatically rebuilt on local SQLite startup before deferring to maintenance mode.
pub const AUTO_REBUILD_EVENT_THRESHOLD: u64 = 50_000;

/// Stable checksum seed for idempotent schema 8 repair and backfill hook.
const MIGRATION_8_CHECKSUM_INPUT: &str = "migration_8_schema_evolution_and_backfills";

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

const MIGRATION_9_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS opened_places (
    actor_key TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    place TEXT NOT NULL,
    opened_at_ms INTEGER NOT NULL,
    PRIMARY KEY (actor_key, decision_id, place)
);

CREATE INDEX IF NOT EXISTS idx_opened_places_run_id
    ON opened_places(run_id);

CREATE INDEX IF NOT EXISTS idx_opened_places_decision_id
    ON opened_places(decision_id);

CREATE TABLE IF NOT EXISTS web_sessions (
    session_hash TEXT PRIMARY KEY,
    auth_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    last_active_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_web_sessions_expires_at
    ON web_sessions(expires_at_ms);

CREATE TABLE IF NOT EXISTS oidc_pending_logins (
    state_hash TEXT PRIMARY KEY,
    code_verifier TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    next_path TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oidc_pending_logins_expires_at
    ON oidc_pending_logins(expires_at_ms);

CREATE TABLE IF NOT EXISTS gateway_run_usage (
    run_id TEXT PRIMARY KEY,
    weighted_tokens INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS rate_limit_windows (
    actor_key TEXT NOT NULL,
    window_minute INTEGER NOT NULL,
    request_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (actor_key, window_minute)
);

CREATE INDEX IF NOT EXISTS idx_rate_limit_windows_minute
    ON rate_limit_windows(window_minute);

CREATE TABLE IF NOT EXISTS workflow_draft_prs (
    project_id TEXT NOT NULL,
    workflow_name TEXT NOT NULL,
    branch_name TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    revision TEXT NOT NULL DEFAULT '',
    head_sha TEXT NOT NULL DEFAULT '',
    pending_head_sha TEXT NOT NULL DEFAULT '',
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (project_id, workflow_name)
);

CREATE TABLE IF NOT EXISTS merge_queue_reconcile_locks (
    project_id TEXT PRIMARY KEY,
    holder_id TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_object_refs_digest
    ON object_refs(digest);
"#;

const MIGRATION_9_WORKER_LEASE_ALTER_SQL: &str =
    "ALTER TABLE worker_leases ADD COLUMN last_heartbeat_ms INTEGER NOT NULL DEFAULT 0;";
const MIGRATION_9_SCHEDULE_GENERATION_ALTER_SQL: &str =
    "ALTER TABLE schedules ADD COLUMN generation INTEGER NOT NULL DEFAULT 1;";
const MIGRATION_9_SCHEDULE_QUEUE_PROJECT_ALTER_SQL: &str =
    "ALTER TABLE schedule_queue ADD COLUMN project_id TEXT NOT NULL DEFAULT 'default';";
const MIGRATION_9_SCHEDULE_QUEUE_GENERATION_ALTER_SQL: &str =
    "ALTER TABLE schedule_queue ADD COLUMN schedule_generation INTEGER NOT NULL DEFAULT 0;";
const MIGRATION_9_SCHEDULE_QUEUE_BACKFILL_SQL: &str = r#"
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
"#;
const MIGRATION_9_INCIDENTS_BACKFILL_SQL: &str = r#"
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

// The aggregate includes live reservations. A late receipt can raise its
// settled component independently without releasing another request's share.
const MIGRATION_10_SQL: &str =
    "ALTER TABLE gateway_run_usage ADD COLUMN reserved_tokens INTEGER NOT NULL DEFAULT 0;";

pub(crate) const WORKSPACE_EVENTS_SQL: &str = "CREATE TABLE IF NOT EXISTS workspace_events (
    stream TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision > 0),
    body TEXT NOT NULL,
    PRIMARY KEY (stream, revision)
);";

pub(crate) const RUN_VOICE_SQL: &str = "CREATE TABLE IF NOT EXISTS run_voice (
    run_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    first_seq BIGINT NOT NULL,
    seq BIGINT NOT NULL,
    at BIGINT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (run_id, session_id, first_seq)
);";

pub(crate) const SIDE_CHAT_SQL: &str = "CREATE TABLE IF NOT EXISTS side_chat (
    run_id TEXT NOT NULL,
    person TEXT NOT NULL,
    id BIGINT NOT NULL,
    at BIGINT NOT NULL,
    open BOOLEAN NOT NULL,
    body TEXT NOT NULL,
    ledger TEXT NOT NULL,
    PRIMARY KEY (run_id, person, id)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_side_chat_open
    ON side_chat(run_id, person) WHERE open;

CREATE TABLE IF NOT EXISTS side_chat_spending (
    run_id TEXT NOT NULL,
    person TEXT NOT NULL,
    id BIGINT NOT NULL,
    at BIGINT NOT NULL,
    weighted_tokens BIGINT NOT NULL,
    cost_usd DOUBLE PRECISION,
    PRIMARY KEY (run_id, person, id)
);

CREATE INDEX IF NOT EXISTS idx_side_chat_spending_day
    ON side_chat_spending(person, at);";

/// Keeps a work item by the work it asks for, where a row said only its project. Each row takes the
/// team and the workflow of its run. The key says `default` for a run whose starter names no
/// project. A row that names no run, or another project than its run's, says nothing about any work
/// and is left behind.
pub(crate) const INCIDENTS_BY_WORK_SQL: &str = "CREATE TABLE incidents_moving AS
SELECT
    substr(i.fingerprint, length('proj:' || s.project_id || ':') + 1) AS fingerprint,
    s.project_id AS project_id,
    COALESCE(e.body_json -> 'target' ->> 'workspace', '') AS workspace,
    r.workflow AS workflow,
    i.active_run_id AS active_run_id,
    i.occurrence_count AS occurrence_count,
    COALESCE(i.cooldown_until_ms, 0) AS cooldown_until_ms
FROM incidents i
JOIN runs r ON r.run_id = i.active_run_id
JOIN events e ON e.run_id = i.active_run_id AND e.seq = 1
JOIN (
    SELECT run_id, COALESCE(
        NULLIF(NULLIF(trim(project_id), ''), '01J00000000000000000000000'), 'default'
    ) AS project_id
    FROM run_starters
) s ON s.run_id = i.active_run_id
    AND substr(i.fingerprint, 1, length('proj:' || s.project_id || ':'))
        = 'proj:' || s.project_id || ':';

DROP TABLE incidents;

CREATE TABLE incidents (
    fingerprint TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace TEXT NOT NULL DEFAULT '',
    workflow TEXT NOT NULL,
    words TEXT NOT NULL DEFAULT '',
    active_run_id TEXT NOT NULL,
    occurrence_count BIGINT NOT NULL DEFAULT 1,
    cooldown_until_ms BIGINT NOT NULL,
    PRIMARY KEY (fingerprint, project_id, workspace, workflow, words)
);

CREATE INDEX idx_incidents_active_run_id
    ON incidents(active_run_id);

INSERT INTO incidents (fingerprint, project_id, workspace, workflow, active_run_id,
                       occurrence_count, cooldown_until_ms)
SELECT fingerprint, project_id, workspace, workflow, active_run_id, occurrence_count,
       cooldown_until_ms
FROM incidents_moving;

DROP TABLE incidents_moving;";

/// Takes out the rows whose run has a first event SQLite cannot read as JSON, which would stop the
/// whole migration. PostgreSQL never stores one.
const UNREADABLE_INCIDENTS_SQL: &str = "DELETE FROM incidents WHERE EXISTS (
    SELECT 1 FROM events e
    WHERE e.run_id = incidents.active_run_id AND e.seq = 1 AND NOT json_valid(e.body_json)
);";

/// Keeps the run each request got for each work it asked for, so that the same request gets it again
/// when others did that work since. `nth` says which of the events that asked for the work of that
/// run it was. The index is for a run that is deleted.
pub(crate) const INCIDENT_REQUESTS_SQL: &str = "CREATE TABLE IF NOT EXISTS incident_requests (
    request_key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace TEXT NOT NULL,
    workflow TEXT NOT NULL,
    words TEXT NOT NULL,
    run_id TEXT NOT NULL,
    nth BIGINT NOT NULL,
    PRIMARY KEY (request_key, fingerprint, project_id, workspace, workflow, words)
);

CREATE INDEX IF NOT EXISTS idx_incident_requests_run_id
    ON incident_requests(run_id);";

/// Keeps each run under the names it has outside Yunta, so that finding it by one reads no log. The
/// index is for a run that is deleted.
pub(crate) const RUN_EXTERNAL_REFS_SQL: &str = "CREATE TABLE IF NOT EXISTS run_external_refs (
    external_ref TEXT NOT NULL,
    run_id TEXT NOT NULL,
    PRIMARY KEY (external_ref, run_id)
);

CREATE INDEX IF NOT EXISTS idx_run_external_refs_run_id
    ON run_external_refs(run_id);";

/// Finds the runs that go on or wait among all that ended, which each change of a run has to count.
const RUNS_STATUS_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_runs_status
    ON runs(status);";

/// Drops a table nobody reads: the log of a run says its branch.
pub(crate) const DROP_ACTIVE_BRANCHES_SQL: &str = "DROP TABLE IF EXISTS active_branches;";

/// Real tokens and dollars in place of a weighted count and of cents at an invented price.
///
/// No row keeps a figure of the old units, because none turns into the new ones. The runs are
/// filled from their log by the rebuild that [`PROJECTION_VERSION`] asks for. A day and a month
/// start again from zero. So does what a person asked on the side, which counts for one day: its
/// dollars were what the whole conversation had cost by each question, so kept they would refuse
/// the day too soon. The gateway raises its count to what the log of the run says before it admits
/// a request.
pub(crate) const REAL_SPEND_SQL: &str = "ALTER TABLE runs DROP COLUMN weighted_tokens;
ALTER TABLE runs DROP COLUMN estimated_cost_cents;
ALTER TABLE runs ADD COLUMN cost_micros BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN tokens BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN unpriced_tokens BIGINT NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN input_tokens BIGINT NOT NULL DEFAULT 0;

DROP TABLE IF EXISTS spend_totals;
CREATE TABLE spend_totals (
    project_id TEXT NOT NULL,
    bucket_kind TEXT NOT NULL,
    bucket_key TEXT NOT NULL,
    cost_micros BIGINT NOT NULL DEFAULT 0,
    tokens BIGINT NOT NULL DEFAULT 0,
    unpriced_tokens BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, bucket_kind, bucket_key)
);

DROP TABLE IF EXISTS gateway_run_usage;
CREATE TABLE gateway_run_usage (
    run_id TEXT PRIMARY KEY,
    tokens BIGINT NOT NULL DEFAULT 0,
    reserved_tokens BIGINT NOT NULL DEFAULT 0,
    updated_at_ms BIGINT NOT NULL
);

DROP TABLE IF EXISTS side_chat_spending;
CREATE TABLE side_chat_spending (
    run_id TEXT NOT NULL,
    person TEXT NOT NULL,
    id BIGINT NOT NULL,
    at BIGINT NOT NULL,
    cost_micros BIGINT NOT NULL DEFAULT 0,
    tokens BIGINT NOT NULL DEFAULT 0,
    unpriced_tokens BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (run_id, person, id)
);
CREATE INDEX idx_side_chat_spending_day ON side_chat_spending(person, at);";

/// What a run's turns say so far, for the next one to be charged from. PostgreSQL reads it in the
/// state it folds with each event.
const RUN_TURNS_SQL: &str = "ALTER TABLE runs ADD COLUMN turns_json TEXT;";

const VISITS_AFTER_FAILURE_SQL: &str =
    "ALTER TABLE runs ADD COLUMN repeat_visits_after_failure INTEGER NOT NULL DEFAULT 0;";
const VISITS_SENT_BACK_SQL: &str =
    "ALTER TABLE runs ADD COLUMN repeat_visits_sent_back INTEGER NOT NULL DEFAULT 0;";
const DROP_REROUTES_SQL: &str = "ALTER TABLE runs DROP COLUMN reroutes;";

pub(crate) const HELD_TASKS_SQL: &str = "CREATE TABLE IF NOT EXISTS held_tasks (
    run_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    node_path TEXT NOT NULL,
    task_id TEXT NOT NULL,
    plan_seq BIGINT NOT NULL,
    until_ms BIGINT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_held_tasks_until
    ON held_tasks(until_ms);";

/// How each run goes on, and whether one of its steps waits.
const HOW_A_RUN_GOES_ON_SQL: &str =
    "ALTER TABLE runs ADD COLUMN holds_place BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN step_waits BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE runs SET holds_place = TRUE WHERE status = 'running';";

/// Finds the runs that hold a place among all that ended, which each run that starts has to count.
pub(crate) const PLACES_INDEX_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_runs_holds_place
    ON runs(run_id) WHERE holds_place;";

const MIGRATION_SQL_PARTS: &[&[&str]] = &[
    &[MIGRATION_1_SQL],
    &[MIGRATION_2_SQL],
    &[MIGRATION_3_SQL],
    &[MIGRATION_4_SQL],
    &[MIGRATION_5_SQL],
    &[MIGRATION_6_SQL],
    &[MIGRATION_7_SQL],
    &[MIGRATION_8_CHECKSUM_INPUT],
    &[
        MIGRATION_9_TABLES_SQL,
        "\n",
        MIGRATION_9_WORKER_LEASE_ALTER_SQL,
        "\n",
        MIGRATION_9_SCHEDULE_GENERATION_ALTER_SQL,
        "\n",
        MIGRATION_9_SCHEDULE_QUEUE_PROJECT_ALTER_SQL,
        "\n",
        MIGRATION_9_SCHEDULE_QUEUE_GENERATION_ALTER_SQL,
        "\n",
        MIGRATION_9_SCHEDULE_QUEUE_BACKFILL_SQL,
        "\n",
        MIGRATION_9_INCIDENTS_BACKFILL_SQL,
    ],
    &[MIGRATION_10_SQL],
    &[WORKSPACE_EVENTS_SQL],
    &[RUN_VOICE_SQL],
    &[SIDE_CHAT_SQL],
    &[
        UNREADABLE_INCIDENTS_SQL,
        "\n",
        INCIDENTS_BY_WORK_SQL,
        "\n",
        INCIDENT_REQUESTS_SQL,
        "\n",
        RUN_EXTERNAL_REFS_SQL,
        "\n",
        RUNS_STATUS_INDEX_SQL,
        "\n",
        DROP_ACTIVE_BRANCHES_SQL,
    ],
    &[REAL_SPEND_SQL, RUN_TURNS_SQL],
    &[
        VISITS_AFTER_FAILURE_SQL,
        "\n",
        VISITS_SENT_BACK_SQL,
        "\n",
        DROP_REROUTES_SQL,
    ],
    &[
        HELD_TASKS_SQL,
        "\n",
        HOW_A_RUN_GOES_ON_SQL,
        PLACES_INDEX_SQL,
    ],
];

/// Returns the ordered forward-only SQLite [`Migrations`] bundle.
#[must_use]
pub fn sqlite_migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(MIGRATION_1_SQL),
        M::up(MIGRATION_2_SQL),
        M::up(MIGRATION_3_SQL),
        M::up(MIGRATION_4_SQL),
        M::up(MIGRATION_5_SQL),
        M::up(MIGRATION_6_SQL),
        M::up(MIGRATION_7_SQL),
        M::up_with_hook("", schema_8_repair_and_backfills_hook),
        M::up_with_hook(
            MIGRATION_9_TABLES_SQL,
            schema_9_add_worker_lease_heartbeat_hook,
        ),
        M::up_with_hook("", add_gateway_reservation_column),
        M::up(WORKSPACE_EVENTS_SQL),
        M::up(RUN_VOICE_SQL),
        M::up(SIDE_CHAT_SQL),
        M::up_with_hook("", keep_incidents_by_work),
        M::up_with_hook("", keep_real_spend),
        M::up_with_hook("", count_repeat_visits),
        M::up_with_hook(HELD_TASKS_SQL, say_how_each_run_goes_on),
    ])
}

fn say_how_each_run_goes_on(tx: &rusqlite::Transaction<'_>) -> rusqlite_migration::HookResult {
    if !table_has_column(tx, "runs", "holds_place")? {
        tx.execute_batch(HOW_A_RUN_GOES_ON_SQL)?;
    }
    tx.execute_batch(PLACES_INDEX_SQL)?;
    Ok(())
}

// Restoring an older schema marker can leave the physical column in place.
// Reapplying the migration must preserve live reservations.
fn add_gateway_reservation_column(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite_migration::HookResult {
    if !table_has_column(tx, "gateway_run_usage", "reserved_tokens")? {
        tx.execute_batch(MIGRATION_10_SQL)?;
    }
    Ok(())
}

// An older schema marker can come back over the tables of today, whose rows stay as they are.
fn keep_incidents_by_work(tx: &rusqlite::Transaction<'_>) -> rusqlite_migration::HookResult {
    if !table_has_column(tx, "incidents", "workflow")? {
        tx.execute_batch(UNREADABLE_INCIDENTS_SQL)?;
        tx.execute_batch(INCIDENTS_BY_WORK_SQL)?;
    }
    tx.execute_batch(INCIDENT_REQUESTS_SQL)?;
    tx.execute_batch(RUN_EXTERNAL_REFS_SQL)?;
    tx.execute_batch(RUNS_STATUS_INDEX_SQL)?;
    tx.execute_batch(DROP_ACTIVE_BRANCHES_SQL)?;
    Ok(())
}

// Restoring an older schema marker can leave the new shape in place. Reapplying the migration
// must not drop what it holds.
fn keep_real_spend(tx: &rusqlite::Transaction<'_>) -> rusqlite_migration::HookResult {
    if table_has_column(tx, "runs", "weighted_tokens")? {
        tx.execute_batch(REAL_SPEND_SQL)?;
    }
    if !table_has_column(tx, "runs", "turns_json")? {
        tx.execute_batch(RUN_TURNS_SQL)?;
    }
    Ok(())
}

/// The columns start at zero. The log has the visits of each run, and
/// [`crate::sqlite::rebuild_projections_on_conn`] writes them.
fn count_repeat_visits(tx: &rusqlite::Transaction<'_>) -> rusqlite_migration::HookResult {
    if !table_has_column(tx, "runs", "repeat_visits_after_failure")? {
        tx.execute_batch(VISITS_AFTER_FAILURE_SQL)?;
    }
    if !table_has_column(tx, "runs", "repeat_visits_sent_back")? {
        tx.execute_batch(VISITS_SENT_BACK_SQL)?;
    }
    if table_has_column(tx, "runs", "reroutes")? {
        tx.execute_batch(DROP_REROUTES_SQL)?;
    }
    Ok(())
}

fn schema_9_add_worker_lease_heartbeat_hook(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite_migration::HookResult {
    if !table_has_column(tx, "worker_leases", "last_heartbeat_ms")? {
        tx.execute_batch(MIGRATION_9_WORKER_LEASE_ALTER_SQL)?;
    }
    if !table_has_column(tx, "schedules", "generation")? {
        tx.execute_batch(MIGRATION_9_SCHEDULE_GENERATION_ALTER_SQL)?;
    }
    if !table_has_column(tx, "schedule_queue", "project_id")? {
        tx.execute_batch(MIGRATION_9_SCHEDULE_QUEUE_PROJECT_ALTER_SQL)?;
    }
    if !table_has_column(tx, "schedule_queue", "schedule_generation")? {
        tx.execute_batch(MIGRATION_9_SCHEDULE_QUEUE_GENERATION_ALTER_SQL)?;
        tx.execute_batch(MIGRATION_9_SCHEDULE_QUEUE_BACKFILL_SQL)?;
    }
    // A table that keeps the project in a column of its own takes no project in the fingerprint.
    if !table_has_column(tx, "incidents", "project_id")? {
        tx.execute_batch(MIGRATION_9_INCIDENTS_BACKFILL_SQL)?;
    }
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
    let pragma = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    let mut stmt = conn.prepare(&pragma)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn schema_8_repair_and_backfills_hook(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite_migration::HookResult {
    // 1. Repair drifted `run_starters.project_id` column without failing on healthy databases.
    if !table_has_column(tx, "run_starters", "project_id")? {
        tx.execute_batch(
            "ALTER TABLE run_starters ADD COLUMN project_id TEXT NOT NULL DEFAULT 'default';",
        )?;
    }

    // 2. Add `run_snapshots.snapshot_version` if absent.
    if !table_has_column(tx, "run_snapshots", "snapshot_version")? {
        tx.execute_batch(
            "ALTER TABLE run_snapshots ADD COLUMN snapshot_version INTEGER NOT NULL DEFAULT 0;",
        )?;
    }

    // 3. Repair or remove pre-schema-2 `merge_queue_items` rows carrying empty/invalid `body_json`.
    repair_empty_merge_queue_items(tx)?;

    // 4. Backfill `audit.allowed = 0` where `allowed = 1` and `detail_json` parses cleanly with `"allowed": false`.
    backfill_audit_allowed_from_detail_json(tx)?;

    // 5. Non-destructively backfill pre-schema-6 zeroed `runs` metrics from existing `events`. Not
    // the weighted tokens: `REAL_SPEND_SQL` drops them, and a replay meets a store without them.
    backfill_pre_schema_6_run_metrics(tx)?;

    Ok(())
}

fn repair_empty_merge_queue_items(tx: &rusqlite::Transaction<'_>) -> Result<(), rusqlite::Error> {
    use yunta_domain::id::Digest;
    use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueItemState};

    let rows: Vec<(String, String, i64, String, i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT item_id, project_id, pr_number, state, updated_at_ms, body_json
             FROM merge_queue_items",
        )?;
        let iter = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        iter.collect::<Result<Vec<_>, _>>()?
    };

    for (item_id, project_id, pr_number, state_raw, updated_at_ms, body_json) in rows {
        if serde_json::from_str::<MergeQueueItem>(&body_json).is_ok() {
            continue;
        }
        let parsed_state =
            serde_json::from_value::<MergeQueueItemState>(serde_json::Value::String(state_raw))
                .ok();
        let valid_pr = u64::try_from(pr_number).ok().filter(|&n| n > 0);
        if let (Some(state), Some(pr_u64)) = (parsed_state, valid_pr) {
            if !item_id.trim().is_empty() && !project_id.trim().is_empty() {
                let tracked: Option<(String, String, String, Option<String>)> = tx
                    .prepare_cached(
                        "SELECT run_id, branch_name, head_sha, merge_sha
                         FROM tracked_prs WHERE project_id = ?1 AND pr_number = ?2",
                    )?
                    .query_row(params![&project_id, pr_number], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .optional()?;
                let (run_id, branch_name, pr_head_sha, merge_sha) =
                    tracked.unwrap_or_else(|| (String::new(), String::new(), String::new(), None));
                let parent_receipt = if !run_id.is_empty() {
                    let raw_finish: Option<String> = tx
                        .prepare_cached(
                            "SELECT body_json FROM events
                             WHERE run_id = ?1 AND kind = 'run_finished'
                             ORDER BY seq DESC LIMIT 1",
                        )?
                        .query_row([&run_id], |r| r.get(0))
                        .optional()?;
                    raw_finish
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                        .and_then(|v| {
                            v.get("receipt")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|d| Digest::parse(d).ok())
                        })
                        .unwrap_or_else(|| Digest::of_bytes(item_id.as_bytes()))
                } else {
                    Digest::of_bytes(item_id.as_bytes())
                };
                let reconstructed = MergeQueueItem {
                    item_id: item_id.clone(),
                    project_id,
                    pr_number: pr_u64,
                    run_id,
                    branch_name,
                    target_branch: "main".to_string(),
                    pr_head_sha,
                    parent_receipt,
                    rejudgment_receipt: None,
                    state,
                    repair_count: 0,
                    requires_human_reapproval: false,
                    human_approved_sha: None,
                    merge_sha,
                    eviction_reason: None,
                    repair_run_id: None,
                    repair_expected_sha: None,
                    updated_at_ms,
                };
                if let Ok(repaired_json) = serde_json::to_string(&reconstructed) {
                    tx.prepare_cached(
                        "UPDATE merge_queue_items SET body_json = ?2 WHERE item_id = ?1",
                    )?
                    .execute(params![&item_id, &repaired_json])?;
                    continue;
                }
            }
        }
        // Quarantine unrecoverable empty-stub row so `list_merge_queue_items()` never fails deserialization.
        tx.prepare_cached("DELETE FROM merge_queue_items WHERE item_id = ?1")?
            .execute([&item_id])?;
    }
    Ok(())
}

fn backfill_audit_allowed_from_detail_json(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(), rusqlite::Error> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare("SELECT id, detail_json FROM audit WHERE allowed = 1")?;
        let iter = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        iter.collect::<Result<Vec<_>, _>>()?
    };
    let mut update = tx.prepare_cached("UPDATE audit SET allowed = 0 WHERE id = ?1")?;
    for (id, detail_json) in rows {
        let is_denied = serde_json::from_str::<serde_json::Value>(&detail_json)
            .ok()
            .and_then(|v| v.get("allowed").and_then(serde_json::Value::as_bool))
            == Some(false);
        if is_denied {
            update.execute([id])?;
        }
    }
    Ok(())
}

fn backfill_pre_schema_6_run_metrics(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(), rusqlite::Error> {
    // Restoring an older schema marker leaves a store without the column of the routes.
    if !table_has_column(tx, "runs", "reroutes")? {
        return Ok(());
    }
    let run_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT r.run_id
             FROM runs r
             INNER JOIN events e ON e.run_id = r.run_id
             WHERE r.reroutes = 0
               AND r.open_findings = 0
               AND r.untrusted_gated = 0
               AND r.engine_faults = 0
               AND r.cache_read_tokens = 0",
        )?;
        let iter = stmt.query_map([], |r| r.get(0))?;
        iter.collect::<Result<Vec<_>, _>>()?
    };
    let mut ev_stmt =
        tx.prepare_cached("SELECT kind, body_json FROM events WHERE run_id = ?1 ORDER BY seq ASC")?;
    let mut upd_stmt = tx.prepare_cached(
        "UPDATE runs
         SET reroutes = ?2,
             open_findings = ?3,
             confined = ?4,
             untrusted_gated = ?5,
             engine_faults = ?6,
             cache_read_tokens = ?7
         WHERE run_id = ?1",
    )?;
    for run_id in run_ids {
        let mut reroutes: i64 = 0;
        let mut open_findings: BTreeSet<String> = BTreeSet::new();
        let mut confined: i64 = 1;
        let mut untrusted_gated: i64 = 0;
        let mut engine_faults: i64 = 0;
        let mut cache_read_tokens: i64 = 0;

        let ev_rows = ev_stmt.query_map([&run_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in ev_rows {
            let (kind, body_json) = row?;
            let val = serde_json::from_str::<serde_json::Value>(&body_json).ok();
            match kind.as_str() {
                "run_created" => {
                    if let Some(ext) = val
                        .as_ref()
                        .and_then(|v| v.get("config"))
                        .and_then(|c| c.get("sandbox_external"))
                        .and_then(serde_json::Value::as_bool)
                    {
                        confined = i64::from(u8::from(!ext));
                    }
                }
                "node_routed" => {
                    reroutes = reroutes.saturating_add(1);
                }
                "finding_posted" => {
                    if let Some(fid) = val
                        .as_ref()
                        .and_then(|v| v.get("id"))
                        .and_then(serde_json::Value::as_str)
                    {
                        open_findings.insert(fid.to_string());
                    }
                }
                "finding_withdrawn" | "finding_settled" => {
                    if let Some(fid) = val
                        .as_ref()
                        .and_then(|v| v.get("id"))
                        .and_then(serde_json::Value::as_str)
                    {
                        open_findings.remove(fid);
                    }
                }
                "decision_opened" => {
                    if val
                        .as_ref()
                        .and_then(|v| v.get("node"))
                        .and_then(serde_json::Value::as_str)
                        == Some(yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH)
                    {
                        untrusted_gated = 1;
                    }
                }
                "engine_fault" => {
                    engine_faults = engine_faults.saturating_add(1);
                }
                "turn_finished" => {
                    if let Some(usage) = val.as_ref().and_then(|v| v.get("usage")) {
                        let cr = usage
                            .get("cache_read")
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|u| i64::try_from(u).ok())
                            .unwrap_or(0);
                        cache_read_tokens = cache_read_tokens.saturating_add(cr);
                    }
                }
                _ => {}
            }
        }
        let open_cnt = i64::try_from(open_findings.len()).unwrap_or(i64::MAX);
        upd_stmt.execute(params![
            &run_id,
            reroutes,
            open_cnt,
            confined,
            untrusted_gated,
            engine_faults,
            cache_read_tokens,
        ])?;
    }
    Ok(())
}

pub(crate) fn migration_checksum_parts(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
    }
    const_hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
struct ColumnSpec {
    name: String,
    col_type: String,
    notnull: bool,
    dflt_value: Option<String>,
    pk: bool,
}

#[derive(Debug, Clone)]
struct PhysicalSchema {
    tables: BTreeMap<String, String>,
    columns: BTreeMap<String, Vec<ColumnSpec>>,
    indexes: BTreeMap<String, String>,
}

fn inspect_physical_schema(conn: &Connection) -> Result<PhysicalSchema, StoreError> {
    let mut tables = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT name, sql FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND sql IS NOT NULL
             ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, sql) = row?;
            tables.insert(name, sql);
        }
    }

    let mut columns = BTreeMap::new();
    for table in tables.keys() {
        let pragma = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
        let mut stmt = conn.prepare(&pragma)?;
        let rows = stmt.query_map([], |r| {
            Ok(ColumnSpec {
                name: r.get(1)?,
                col_type: r.get(2)?,
                notnull: r.get::<_, i64>(3)? != 0,
                dflt_value: r.get(4)?,
                pk: r.get::<_, i64>(5)? != 0,
            })
        })?;
        let mut cols = Vec::new();
        for row in rows {
            cols.push(row?);
        }
        columns.insert(table.clone(), cols);
    }

    let mut indexes = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT name, sql FROM sqlite_master
             WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex_%' AND sql IS NOT NULL
             ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, sql) = row?;
            indexes.insert(name, sql);
        }
    }

    Ok(PhysicalSchema {
        tables,
        columns,
        indexes,
    })
}

fn reference_schema_for_version(target_version: u32) -> Result<PhysicalSchema, StoreError> {
    if target_version == 0 {
        return Err(StoreError::Migration(
            "cannot verify schema contract for target version 0".to_string(),
        ));
    }
    if target_version > SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: target_version,
            supported: SCHEMA_VERSION,
        });
    }
    let mut ref_conn = Connection::open_in_memory()?;
    sqlite_migrations()
        .to_version(&mut ref_conn, target_version as usize)
        .map_err(|err| StoreError::Migration(err.to_string()))?;
    inspect_physical_schema(&ref_conn)
}

/// Verifies that the live SQLite schema in `conn` contains every table, column,
/// and non-auto index expected by an ephemeral reference database migrated to `target_version`.
pub fn verify_sqlite_schema_contract_for_version(
    conn: &Connection,
    target_version: u32,
) -> Result<(), StoreError> {
    let expected = reference_schema_for_version(target_version)?;
    let actual = inspect_physical_schema(conn)?;

    let mut missing_tables = Vec::new();
    let mut missing_columns = Vec::new();
    let mut missing_indexes = Vec::new();

    for (table, expected_cols) in &expected.columns {
        if let Some(actual_cols) = actual.columns.get(table) {
            let actual_names: BTreeSet<&str> =
                actual_cols.iter().map(|c| c.name.as_str()).collect();
            for col in expected_cols {
                if !actual_names.contains(col.name.as_str()) {
                    missing_columns.push(format!("{table}.{}", col.name));
                }
            }
        } else {
            missing_tables.push(table.clone());
        }
    }

    for idx in expected.indexes.keys() {
        if !actual.indexes.contains_key(idx) {
            missing_indexes.push(idx.clone());
        }
    }

    if !missing_tables.is_empty() || !missing_columns.is_empty() || !missing_indexes.is_empty() {
        let mut parts = Vec::new();
        if !missing_tables.is_empty() {
            parts.push(format!("missing tables: {}", missing_tables.join(", ")));
        }
        if !missing_columns.is_empty() {
            parts.push(format!("missing columns: {}", missing_columns.join(", ")));
        }
        if !missing_indexes.is_empty() {
            parts.push(format!("missing indexes: {}", missing_indexes.join(", ")));
        }
        return Err(StoreError::SchemaDrift {
            detail: parts.join("; "),
            missing_tables,
            missing_columns,
            missing_indexes,
        });
    }
    Ok(())
}

/// Verifies that the live SQLite schema in `conn` matches [`SCHEMA_VERSION`].
pub fn verify_sqlite_schema_contract(conn: &Connection) -> Result<(), StoreError> {
    verify_sqlite_schema_contract_for_version(conn, SCHEMA_VERSION)
}

/// Writes a `VACUUM INTO` SQLite backup inside a private `0700` staging directory,
/// restricts the file mode to `0600`, and atomically renames it to `backup_path`
/// so secrets are never briefly readable under the process umask.
pub(crate) fn write_private_vacuum_backup(
    conn: &Connection,
    backup_path: &Path,
) -> Result<(), StoreError> {
    let parent = backup_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let stage_dir = tempfile::Builder::new()
        .prefix(".yunta-vacuum-")
        .tempdir_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            stage_dir.path(),
            std::fs::Permissions::from_mode(PRIVATE_BACKUP_DIR_MODE),
        )?;
    }
    let staged_file = stage_dir.path().join("backup.db");
    conn.execute("VACUUM INTO ?1", [staged_file.to_string_lossy().as_ref()])?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            &staged_file,
            std::fs::Permissions::from_mode(PRE_MIGRATE_BACKUP_MODE),
        )?;
    }
    std::fs::rename(&staged_file, backup_path)?;
    Ok(())
}

fn write_pre_migrate_backup(conn: &Connection, backup_path: &Path) -> Result<(), StoreError> {
    write_private_vacuum_backup(conn, backup_path)
}

/// Applies pending forward migrations via `rusqlite_migration`, verifying
/// recorded migration checksums, verifying the physical schema contract before
/// sealing any metadata, and taking a `0600` `VACUUM INTO` backup before
/// upgrading an existing on-disk database.
pub fn migrate(conn: &mut Connection, db_path: Option<&Path>) -> Result<(), StoreError> {
    let meta_version = read_schema_version(conn)?;
    let user_version = read_user_version(conn)?;
    let start_version = meta_version.max(user_version);
    if start_version > SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: start_version,
            supported: SCHEMA_VERSION,
        });
    }

    verify_recorded_checksums(conn, start_version)?;

    if start_version > 0 && user_version < start_version {
        conn.pragma_update(None, "user_version", start_version)?;
    }

    if start_version == SCHEMA_VERSION {
        verify_sqlite_schema_contract(conn)?;
        record_migration_metadata(conn)?;
        return Ok(());
    }

    if start_version > 0 {
        if let Some(path) = db_path {
            let backup_path = path.with_extension(format!("pre-migrate-{start_version}.db"));
            write_pre_migrate_backup(conn, &backup_path)?;
        }
    }

    sqlite_migrations()
        .to_latest(conn)
        .map_err(|err| StoreError::Migration(err.to_string()))?;

    // Verify physical schema contract BEFORE sealing any migration checksums.
    verify_sqlite_schema_contract(conn)?;
    record_migration_metadata(conn)?;
    Ok(())
}

/// Safely repairs additive SQLite schema drift (missing tables, missing nullable/defaulted
/// non-PK columns, and missing non-auto indexes) against [`SCHEMA_VERSION`], writing a `0600`
/// `VACUUM INTO` backup first when `db_path` is provided and verifying both the physical schema
/// contract and `PRAGMA integrity_check` before returning.
pub fn repair_sqlite_schema_drift(
    conn: &mut Connection,
    db_path: Option<&Path>,
) -> Result<Option<PathBuf>, StoreError> {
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

    let backup_path = if let Some(path) = db_path {
        let ts_ms = jiff::Timestamp::now().as_millisecond();
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("yunta");
        let backup = path.with_file_name(format!("{stem}.pre-migrate-repair-{ts_ms}.db"));
        write_pre_migrate_backup(conn, &backup)?;
        Some(backup)
    } else {
        None
    };

    if current > 0 && user_version < current {
        conn.pragma_update(None, "user_version", current)?;
    }
    if current < SCHEMA_VERSION {
        sqlite_migrations()
            .to_latest(conn)
            .map_err(|err| StoreError::Migration(err.to_string()))?;
    }

    let expected = reference_schema_for_version(SCHEMA_VERSION)?;
    let actual = inspect_physical_schema(conn)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (table, create_sql) in &expected.tables {
        if !actual.tables.contains_key(table) {
            tx.execute_batch(create_sql)?;
        }
    }

    for (table, expected_cols) in &expected.columns {
        if let Some(actual_cols) = actual.columns.get(table) {
            let actual_names: BTreeSet<&str> =
                actual_cols.iter().map(|c| c.name.as_str()).collect();
            for col in expected_cols {
                if actual_names.contains(col.name.as_str()) {
                    continue;
                }
                if col.pk || (col.notnull && col.dflt_value.is_none()) {
                    return Err(StoreError::Migration(format!(
                        "non-additive schema drift on `{table}.{}` cannot be repaired automatically",
                        col.name
                    )));
                }
                let mut ddl = format!(
                    "ALTER TABLE \"{}\" ADD COLUMN \"{}\"",
                    table.replace('"', "\"\""),
                    col.name.replace('"', "\"\""),
                );
                if !col.col_type.trim().is_empty() {
                    ddl.push(' ');
                    ddl.push_str(col.col_type.trim());
                }
                if col.notnull {
                    ddl.push_str(" NOT NULL");
                }
                if let Some(ref dflt) = col.dflt_value {
                    ddl.push_str(" DEFAULT ");
                    ddl.push_str(dflt);
                }
                ddl.push(';');
                tx.execute_batch(&ddl)?;
            }
        }
    }

    for (idx, create_sql) in &expected.indexes {
        if !actual.indexes.contains_key(idx) {
            tx.execute_batch(create_sql)?;
        }
    }
    tx.commit()?;

    verify_sqlite_schema_contract(conn)?;
    verify_integrity_on_conn(conn)?;
    record_migration_metadata(conn)?;
    Ok(backup_path)
}

fn verify_integrity_on_conn(conn: &Connection) -> Result<(), StoreError> {
    let mut stmt = conn.prepare("PRAGMA integrity_check;")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut problems = Vec::new();
    for row in rows {
        let line = row?;
        if !line.eq_ignore_ascii_case("ok") {
            problems.push(line);
        }
    }
    if !problems.is_empty() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("sqlite integrity_check failed: {}", problems.join("; ")),
        )));
    }
    Ok(())
}

/// Restores `db_path` atomically from `backup_path` after removing any sibling
/// `-wal`, `-shm`, and `-journal` sidecars and enforcing `0600` permissions on Unix.
///
/// Callers must close all SQLite connections and hold [`crate::lock::DatabaseFileLock`]
/// before invoking this function.
pub fn rollback_sqlite_from_backup(db_path: &Path, backup_path: &Path) -> Result<(), StoreError> {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let tmp = tempfile::Builder::new()
        .prefix(".yunta.db.rollback.")
        .tempfile_in(parent)?;
    std::fs::copy(backup_path, tmp.path())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            tmp.path(),
            std::fs::Permissions::from_mode(PRE_MIGRATE_BACKUP_MODE),
        )?;
    }
    tmp.as_file().sync_all()?;

    // Remove WAL/SHM/journal sidecars strictly AFTER the replacement copy is staged and synced.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        let sidecar = PathBuf::from(os);
        if std::fs::symlink_metadata(&sidecar).is_ok() {
            std::fs::remove_file(&sidecar)?;
        }
    }

    tmp.persist(db_path)
        .map_err(|err| StoreError::Io(err.error))?;
    Ok(())
}

/// Reads the stored `meta.projection_version`, returning `0` when absent.
pub fn read_projection_version(conn: &Connection) -> Result<u32, StoreError> {
    if !has_meta_table(conn)? {
        return Ok(0);
    }
    let val: Option<String> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = 'projection_version'")?
        .query_row([], |row| row.get(0))
        .optional()?;
    Ok(val.and_then(|s| s.parse::<u32>().ok()).unwrap_or(0))
}

/// Stamps `meta.projection_version` inside an open connection or transaction.
pub fn write_projection_version(conn: &Connection, version: u32) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO meta (key, value) VALUES ('projection_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute([version.to_string()])?;
    Ok(())
}

/// Non-destructively backfills missing `run_starters` rows from `events WHERE kind = 'run_created'`.
pub fn backfill_sqlite_run_starters_additive(tx: &Connection) -> Result<usize, StoreError> {
    let rows: Vec<(String, i64, String, String)> = {
        let mut stmt = tx.prepare_cached(
            "SELECT run_id, at_ms, actor_json, body_json
             FROM events WHERE kind = 'run_created'",
        )?;
        let iter = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        iter.collect::<Result<Vec<_>, _>>()?
    };

    let mut inserted = 0usize;
    let mut ins = tx.prepare_cached(
        "INSERT OR IGNORE INTO run_starters (run_id, actor_id, project_id, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (run_id, at_ms, actor_json, body_json) in rows {
        let actor_id = serde_json::from_str::<serde_json::Value>(&actor_json)
            .ok()
            .and_then(|v| {
                v.get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "engine".to_string());
        let project = serde_json::from_str::<serde_json::Value>(&body_json)
            .ok()
            .and_then(|v| {
                v.get("spend_project")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "default".to_string());
        inserted += ins.execute(params![&run_id, &actor_id, &project, at_ms])?;
    }
    Ok(inserted)
}

/// Checks and advances `meta.projection_version` on SQLite:
/// - `stored == 0`: performs additive `run_starters` backfill and stamps version `1`
///   (returning `Ok(false)` when `target == 1`, or falling through when `target > 1`).
/// - `0 < stored < target`: returns `Ok(true)` when `event_count <= threshold` so the caller rebuilds
///   projections automatically, or `Err(StoreError::MaintenanceRequired)` above `threshold`.
/// - `stored > target`: returns `Err(StoreError::NewerDatabase)`.
pub fn check_and_advance_sqlite_projection_version(
    conn: &mut Connection,
) -> Result<bool, StoreError> {
    check_and_advance_sqlite_projection_version_for(
        conn,
        PROJECTION_VERSION,
        AUTO_REBUILD_EVENT_THRESHOLD,
    )
}

pub(crate) fn check_and_advance_sqlite_projection_version_for(
    conn: &mut Connection,
    target_version: u32,
    threshold: u64,
) -> Result<bool, StoreError> {
    let mut stored = read_projection_version(conn)?;
    if stored > target_version {
        return Err(StoreError::NewerDatabase {
            found: stored,
            supported: target_version,
        });
    }
    if stored == target_version {
        return Ok(false);
    }
    if stored == 0 {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        backfill_sqlite_run_starters_additive(&tx)?;
        write_projection_version(&tx, 1)?;
        tx.commit()?;
        stored = 1;
        if stored >= target_version {
            return Ok(false);
        }
    }
    let event_count: u64 = {
        let raw: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM events")?
            .query_row([], |r| r.get(0))?;
        u64::try_from(raw).unwrap_or(0)
    };
    if event_count <= threshold {
        Ok(true)
    } else {
        Err(StoreError::MaintenanceRequired {
            reason: format!(
                "projection version {stored} requires rebuild to version {target_version} ({} automatic threshold {threshold})",
                counted(event_count as usize, "event exceeds", "events exceed")
            ),
            pending_rebuild_events: event_count,
        })
    }
}

/// Read-only inspection summary of a local SQLite database file (creating zero files on disk).
#[derive(Debug, Clone)]
pub struct SqliteInspectionReport {
    pub exists: bool,
    pub schema_version: u32,
    pub projection_version: u32,
    pub event_count: u64,
    pub pending_schema_upgrade: bool,
    pub schema_drift: Option<String>,
    pub pending_projection_rebuild: bool,
    pub policy_bundle_json: Option<String>,
}

/// Inspects `db_path` strictly read-only without creating or mutating any database or WAL files.
///
/// Fails closed immediately on [`StoreError::NewerDatabase`] or [`StoreError::ChecksumMismatch`].
pub fn inspect_sqlite_readonly(db_path: &Path) -> Result<SqliteInspectionReport, StoreError> {
    if !db_path.exists() {
        return Ok(SqliteInspectionReport {
            exists: false,
            schema_version: 0,
            projection_version: 0,
            event_count: 0,
            pending_schema_upgrade: false,
            schema_drift: None,
            pending_projection_rebuild: false,
            policy_bundle_json: None,
        });
    }
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let has_wal = PathBuf::from(wal_os).exists();
    let conn = if !has_wal {
        // When no live `-wal` file exists, open with `immutable=1` so SQLite does not
        // create empty `-shm`/`-wal` sidecar files on cleanly closed WAL-mode databases.
        let encoded = db_path
            .to_string_lossy()
            .replace('\\', "/")
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let uri = format!("file:{encoded}?immutable=1");
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?
    } else {
        Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?
    };
    let meta_version = read_schema_version(&conn)?;
    let user_version = read_user_version(&conn)?;
    let current = meta_version.max(user_version);
    if current > SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    verify_recorded_checksums(&conn, current)?;

    let projection_version = read_projection_version(&conn)?;
    if projection_version > PROJECTION_VERSION {
        return Err(StoreError::NewerDatabase {
            found: projection_version,
            supported: PROJECTION_VERSION,
        });
    }

    let has_events = conn
        .prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'events'")?
        .query_row([], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    let event_count: u64 = if has_events {
        let raw: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM events")?
            .query_row([], |r| r.get(0))?;
        u64::try_from(raw).unwrap_or(0)
    } else {
        0
    };

    let pending_schema_upgrade = current < SCHEMA_VERSION;
    let schema_drift = if current == 0 {
        None
    } else {
        match verify_sqlite_schema_contract_for_version(&conn, current) {
            Ok(()) => None,
            Err(StoreError::SchemaDrift { detail, .. }) => Some(detail),
            Err(err) => return Err(err),
        }
    };

    let pending_projection_rebuild =
        projection_version > 0 && projection_version < PROJECTION_VERSION;

    let has_policy = conn
        .prepare_cached(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'policy_state'",
        )?
        .query_row([], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    let policy_bundle_json = if has_policy {
        conn.prepare_cached("SELECT bundle_json FROM policy_state WHERE id = 1")?
            .query_row([], |r| r.get::<_, String>(0))
            .optional()?
    } else {
        None
    };

    Ok(SqliteInspectionReport {
        exists: true,
        schema_version: current,
        projection_version,
        event_count,
        pending_schema_upgrade,
        schema_drift,
        pending_projection_rebuild,
        policy_bundle_json,
    })
}

/// Maintenance steps requested against a local SQLite database file.
#[derive(Debug, Clone, Default)]
pub struct SqliteMaintenanceRequest {
    /// Run forward schema migrations and additive physical schema drift repair; projections never
    /// stamped are rebuilt with them.
    pub repair_or_upgrade_schema: bool,
    /// Rebuild all derived projection tables and stamp [`PROJECTION_VERSION`].
    pub rebuild_projections: bool,
    /// Clear the persisted `policy_state` bundle row (`DELETE FROM policy_state`).
    pub clear_policy_state: bool,
}

/// Outcome of applying local SQLite maintenance steps.
#[derive(Debug, Clone)]
pub struct SqliteMaintenanceOutcome {
    /// Path of the `0600` `VACUUM INTO` backup written before mutating the database.
    pub backup_path: Option<PathBuf>,
    /// Number of replayed events when projections were rebuilt: on `rebuild_projections`, or
    /// when a schema repair met projections never stamped.
    pub rebuilt_events: Option<usize>,
    /// Whether `policy_state` was cleared.
    pub cleared_policy_state: bool,
}

/// Applies requested local SQLite maintenance steps (schema upgrade/repair,
/// projection rebuild, and/or policy state reset) with a `0600` `VACUUM INTO`
/// pre-mutation backup, schema contract + `PRAGMA integrity_check` verification,
/// and WAL-clean rollback on failure.
///
/// Callers must hold [`crate::lock::DatabaseFileLock`] and ensure zero other
/// SQLite connections are open to `db_path`.
pub fn apply_sqlite_maintenance_steps(
    db_path: &Path,
    req: SqliteMaintenanceRequest,
) -> Result<SqliteMaintenanceOutcome, StoreError> {
    if !req.repair_or_upgrade_schema && !req.rebuild_projections && !req.clear_policy_state {
        return Ok(SqliteMaintenanceOutcome {
            backup_path: None,
            rebuilt_events: None,
            cleared_policy_state: false,
        });
    }

    let mut backup_path: Option<PathBuf> = None;
    let run_result: Result<SqliteMaintenanceOutcome, StoreError> = (|| {
        let mut conn = Connection::open(db_path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;

        let meta_version = read_schema_version(&conn)?;
        let user_version = read_user_version(&conn)?;
        let current = meta_version.max(user_version);
        if current > SCHEMA_VERSION {
            return Err(StoreError::NewerDatabase {
                found: current,
                supported: SCHEMA_VERSION,
            });
        }
        verify_recorded_checksums(&conn, current)?;

        if current > 0 {
            let ts_ms = jiff::Timestamp::now().as_millisecond();
            let stem = db_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("yunta");
            let backup = db_path.with_file_name(format!("{stem}.pre-migrate-repair-{ts_ms}.db"));
            write_pre_migrate_backup(&conn, &backup)?;
            backup_path = Some(backup);
        }

        let mut rebuild = req.rebuild_projections;
        if req.repair_or_upgrade_schema {
            repair_sqlite_schema_drift(&mut conn, None)?;
            // A database whose projections were never stamped takes the current ones with its
            // schema, whatever its size: maintenance an operator applies is where a rebuild
            // belongs.
            if !rebuild && read_projection_version(&conn)? == 0 {
                rebuild = check_and_advance_sqlite_projection_version_for(
                    &mut conn,
                    PROJECTION_VERSION,
                    u64::MAX,
                )?;
            }
        }
        let rebuilt_events = if rebuild {
            let counts = crate::sqlite::rebuild_projections_on_conn(&mut conn)?;
            Some(counts.events_replayed)
        } else {
            None
        };

        let cleared_policy_state = if req.clear_policy_state {
            crate::server_state::clear_policy_bundle_on_conn(&conn)?;
            true
        } else {
            false
        };

        let post_version = read_schema_version(&conn)?.max(read_user_version(&conn)?);
        if post_version > 0 && (req.repair_or_upgrade_schema || req.rebuild_projections) {
            verify_sqlite_schema_contract_for_version(&conn, post_version)?;
        }
        verify_integrity_on_conn(&conn)?;
        // best-effort: flush WAL before closing maintenance handle.
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");

        Ok(SqliteMaintenanceOutcome {
            backup_path: backup_path.clone(),
            rebuilt_events,
            cleared_policy_state,
        })
    })();

    match run_result {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            // Temporary SQLite connection has already dropped above.
            if let Some(ref backup) = backup_path {
                if let Err(rb_err) = rollback_sqlite_from_backup(db_path, backup) {
                    return Err(StoreError::Migration(format!(
                        "maintenance failed ({err}); rollback from `{}` also failed: {rb_err}",
                        backup.display()
                    )));
                }
            }
            Err(err)
        }
    }
}

pub(crate) fn read_user_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(u32::try_from(raw).unwrap_or(0))
}

/// Verifies every recorded `migration_checksum_<n>` entry up to `applied_version`.
pub fn verify_recorded_checksums(
    conn: &Connection,
    applied_version: u32,
) -> Result<(), StoreError> {
    if applied_version == 0 || !has_meta_table(conn)? {
        return Ok(());
    }
    let applied = usize::try_from(applied_version).unwrap_or(0);
    for (idx, parts) in MIGRATION_SQL_PARTS.iter().take(applied).enumerate() {
        let num = idx + 1;
        let key = format!("migration_checksum_{num}");
        let stored: Option<String> = conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
            .query_row([&key], |row| row.get(0))
            .optional()?;
        if let Some(found) = stored {
            let expected = migration_checksum_parts(parts);
            if found != expected {
                return Err(StoreError::ChecksumMismatch {
                    migration: num,
                    expected,
                    found,
                });
            }
        }
    }
    Ok(())
}

/// Seals migration metadata and checksums strictly after physical schema contract verification passes.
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
        // Physical schema contract has already passed 100%, so sealing executed and missing
        // pre-checksum entries is truthful.
        for (idx, parts) in MIGRATION_SQL_PARTS.iter().enumerate() {
            let key = format!("migration_checksum_{}", idx + 1);
            let sum = migration_checksum_parts(parts);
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
    fn replaying_migrations_over_the_current_shape_keeps_what_it_holds() {
        let mut conn = Connection::open_in_memory().unwrap();
        let migrations = sqlite_migrations();
        migrations.to_latest(&mut conn).unwrap();
        conn.execute_batch(
            "INSERT INTO gateway_run_usage (run_id, tokens, reserved_tokens, updated_at_ms)
             VALUES ('job', 970, 20, 1);
             INSERT INTO spend_totals (project_id, bucket_kind, bucket_key, cost_micros, tokens)
             VALUES ('shop', 'day', '2026-12-27', 1500000, 900);
             INSERT INTO side_chat_spending (run_id, person, id, at, cost_micros, tokens)
             VALUES ('job', 'ana', 1, 1, 250000, 40);",
        )
        .unwrap();
        let held = |db: &Connection, sql: &str| -> (i64, i64) {
            db.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
        };
        for marker in [7, 9, 13, 14] {
            conn.pragma_update(None, "user_version", marker).unwrap();
            migrations.to_latest(&mut conn).unwrap();
            for (sql, kept) in [
                (
                    "SELECT tokens, reserved_tokens FROM gateway_run_usage",
                    (970, 20),
                ),
                (
                    "SELECT cost_micros, tokens FROM spend_totals",
                    (1_500_000, 900),
                ),
                (
                    "SELECT cost_micros, tokens FROM side_chat_spending",
                    (250_000, 40),
                ),
            ] {
                assert_eq!(held(&conn, sql), kept, "from {marker}: {sql}");
            }
        }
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
        assert!(matches!(
            err,
            StoreError::ChecksumMismatch { migration: 1, .. }
        ));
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
        for (idx, parts) in MIGRATION_SQL_PARTS.iter().take(6).enumerate() {
            let ver = i64::try_from(idx + 1).unwrap();
            let joined = parts.concat();
            conn.execute_batch(&joined).unwrap();
            let digest = migration_checksum_parts(parts);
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

    #[test]
    fn locked_sqlite_migration_checksums_never_mutate() {
        let expected = [
            "fc914443330e2f0c9336a8222f2cd3646f7145088c0cb05c8d05b1d7c6abf570",
            "de2655999f8addac98e2f7ad0ad459b0c7a91d0d8a81345a2ce20d1c4eef777b",
            "a4e31955d4c9b347cd9e767b99d86d143e8feb3a45e8fba125a051dbc53cbf3e",
            "17b7a1bf8e6bed2c032059aadeb1580084b636d305e745cdc8904dea58da4b62",
            "d132656469c9583f6fa9c6ed2e405e92b388f9a9155454019f8565b900fc784f",
            "ef8977ccb03e278bf22c23462d2471ef9738d42f8495005f927a0e3d2d94b520",
            "b49269899efcf8abdeb045804ae20f77847bcc60f1c9cf252a2059d36472f372",
            "a682707c13074d9b2790f042c81bad6ad88b85455948a127bc43785217896d0c",
            "c521da1705ec2ac35bb9735aafede16a36819263a1d18cf906e27ad7df132a00",
            "a7bd28bda48db47b49bf276ca18d66a05a68561ab2b77a1682b731a73f1a553f",
            "668d719194f81f67ed317403eeed9a6a61d1657829a4e8ffea663fb9f228a7c1",
            "251ae1c27cfd9c7f2ef4ffec16c6dca8f71c8393e515e07831e7314e601ad567",
            "8e1f4206a6b735c7104ebc2a71d11fee702187d356e60526e0a446b7ee4cc7ec",
            "56f555479791ddc07e52f9025224559ccae047f94888384a0fdb85d6fa8fad65",
            "6ab45b141a07572d0735d3c2f9cdff3c02449f4e938358bdd2bf708e92759a2a",
            "b282877f700b3ae3ad4d0431c2b31ba769fff5e7532872bb8da128895afdc443",
            "7cae859af61165734a76cda9aabc424230f14827362b03039c6c5863cce5dba7",
        ];
        assert_eq!(MIGRATION_SQL_PARTS.len(), expected.len());
        assert_eq!(expected.len(), usize::try_from(SCHEMA_VERSION).unwrap());
        for (idx, (parts, exp)) in MIGRATION_SQL_PARTS.iter().zip(expected.iter()).enumerate() {
            assert_eq!(
                migration_checksum_parts(parts),
                *exp,
                "SQLite migration {} checksum changed; shipped migrations are immutable",
                idx + 1
            );
        }
    }

    #[test]
    fn drifted_schema_6_database_detected_backed_up_and_repaired_by_migration_8() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("yunta.db");
        let mut conn = Connection::open(&db_path).unwrap();
        for (idx, parts) in MIGRATION_SQL_PARTS.iter().take(6).enumerate() {
            let joined = parts.concat();
            conn.execute_batch(&joined).unwrap();
            let num = idx + 1;
            let sum = migration_checksum_parts(parts);
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                [format!("migration_checksum_{num}"), sum],
            )
            .unwrap();
        }
        // Recreate drifted 3-column `run_starters` without `project_id` while keeping fabricated checksum 4.
        conn.execute_batch(
            "DROP TABLE run_starters;
             CREATE TABLE run_starters (
                 run_id TEXT PRIMARY KEY,
                 actor_id TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );
             INSERT INTO meta (key, value) VALUES ('schema_version', '6')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 6i64).unwrap();

        let drift_err = verify_sqlite_schema_contract_for_version(&conn, 6).unwrap_err();
        match drift_err {
            StoreError::SchemaDrift {
                missing_columns, ..
            } => {
                assert!(
                    missing_columns
                        .iter()
                        .any(|c| c == "run_starters.project_id"),
                    "expected run_starters.project_id in {missing_columns:?}"
                );
            }
            other => panic!("expected SchemaDrift, got {other:?}"),
        }

        migrate(&mut conn, Some(&db_path))
            .expect("migration 8 must repair run_starters.project_id");
        verify_sqlite_schema_contract(&conn).expect("schema contract must pass after upgrade");
        let backup = db_path.with_extension("pre-migrate-6.db");
        assert!(backup.is_file(), "pre-migrate-6.db backup must be created");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "pre-migrate backup must be mode 0600");
        }
        drop(conn);

        // Open through SqliteStore and verify run_starters operations succeed.
        let store = crate::sqlite::SqliteStore::open(&db_path).expect("open repaired store");
        store
            .record_run_starter("run-repaired", "alice", "proj-a", 1234)
            .expect("record_run_starter must succeed");
        assert_eq!(
            store.get_run_project("run-repaired").unwrap(),
            Some("proj-a".to_string())
        );

        // Healthy schema-7 DB upgrades to 8 idempotently.
        let healthy_path = dir.path().join("healthy7.db");
        let mut hconn = Connection::open(&healthy_path).unwrap();
        for (idx, parts) in MIGRATION_SQL_PARTS.iter().take(7).enumerate() {
            let joined = parts.concat();
            hconn.execute_batch(&joined).unwrap();
            let num = idx + 1;
            let sum = migration_checksum_parts(parts);
            hconn
                .execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    [format!("migration_checksum_{num}"), sum],
                )
                .unwrap();
        }
        hconn
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '7')",
                [],
            )
            .unwrap();
        hconn.pragma_update(None, "user_version", 7i64).unwrap();
        migrate(&mut hconn, Some(&healthy_path)).expect("healthy 7 -> 8 upgrade");
        migrate(&mut hconn, Some(&healthy_path)).expect("idempotent re-run at 8");
    }

    #[test]
    fn post_upgrade_additive_drift_repair_non_additive_fail_closed_and_wal_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("drift8.db");
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        migrate(&mut conn, Some(&db_path)).unwrap();

        // Drop an additive column (`tokens.local_person` has NOT NULL DEFAULT 0).
        conn.execute_batch("ALTER TABLE tokens DROP COLUMN local_person;")
            .unwrap();
        let err = verify_sqlite_schema_contract(&conn).unwrap_err();
        assert!(matches!(
            err,
            StoreError::SchemaDrift {
                ref missing_columns,
                ..
            } if missing_columns.iter().any(|c| c == "tokens.local_person")
        ));

        let backup = repair_sqlite_schema_drift(&mut conn, Some(&db_path))
            .expect("additive drift repair succeeds")
            .expect("backup written");
        assert!(backup.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        verify_sqlite_schema_contract(&conn).unwrap();

        // Simulate a clean backup followed by a write creating live -wal/-shm, then rollback.
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('rollback_marker', 'before')",
            [],
        )
        .unwrap();
        let good_backup = dir.path().join("good_backup.db");
        write_pre_migrate_backup(&conn, &good_backup).unwrap();
        conn.execute(
            "UPDATE meta SET value = 'after_corrupt_step' WHERE key = 'rollback_marker'",
            [],
        )
        .unwrap();
        // Ensure WAL sidecar exists while connection is open, then close before rollback.
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        assert!(wal_path.exists(), "WAL file should exist before close");
        drop(conn);
        // Write synthetic -wal and -shm files to ensure rollback clears all sidecars.
        std::fs::write(&wal_path, b"stale wal bytes").unwrap();
        let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
        std::fs::write(&shm_path, b"stale shm bytes").unwrap();

        rollback_sqlite_from_backup(&db_path, &good_backup).expect("WAL-clean rollback");
        assert!(!wal_path.exists(), "rollback must remove -wal");
        assert!(!shm_path.exists(), "rollback must remove -shm");

        let reopened = Connection::open(&db_path).unwrap();
        let marker: String = reopened
            .query_row(
                "SELECT value FROM meta WHERE key = 'rollback_marker'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, "before");

        // Non-additive drift: recreate `runs` without required NOT NULL non-defaulted column `workflow`.
        let mut non_add = Connection::open_in_memory().unwrap();
        migrate(&mut non_add, None).unwrap();
        non_add
            .execute_batch(
                "DROP TABLE runs;
                 CREATE TABLE runs (run_id TEXT PRIMARY KEY);",
            )
            .unwrap();
        let err = repair_sqlite_schema_drift(&mut non_add, None).unwrap_err();
        assert!(
            matches!(err, StoreError::Migration(ref msg) if msg.contains("non-additive")),
            "expected non-additive failure, got {err:?}"
        );
    }

    #[test]
    fn schema_4_with_dropped_column_never_receives_fabricated_checksum() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATION_1_SQL).unwrap();
        conn.execute_batch(MIGRATION_2_SQL).unwrap();
        conn.execute_batch(MIGRATION_3_SQL).unwrap();
        conn.execute_batch(MIGRATION_4_SQL).unwrap();
        conn.execute_batch(
            "ALTER TABLE tokens DROP COLUMN local_person;
             INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '4');",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 4i64).unwrap();

        let err = migrate(&mut conn, None).unwrap_err();
        assert!(
            matches!(
                err,
                StoreError::SchemaDrift {
                    ref missing_columns,
                    ..
                } if missing_columns.iter().any(|c| c == "tokens.local_person")
            ),
            "expected SchemaDrift on tokens.local_person, got {err:?}"
        );

        let sum4: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'migration_checksum_4'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert!(
            sum4.is_none(),
            "migrate() must never fabricate migration_checksum_4 on a drifted DB"
        );
    }

    #[test]
    fn migration_8_repairs_merge_queue_backfills_audit_and_run_metrics() {
        let mut conn = Connection::open_in_memory().unwrap();
        for (idx, parts) in MIGRATION_SQL_PARTS.iter().take(7).enumerate() {
            let joined = parts.concat();
            conn.execute_batch(&joined).unwrap();
            let num = idx + 1;
            let sum = migration_checksum_parts(parts);
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                [format!("migration_checksum_{num}"), sum],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '7')",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 7i64).unwrap();

        // 1. Seed a recoverable pre-schema-2 merge_queue_items row and an unrecoverable stub row.
        conn.execute(
            "INSERT INTO merge_queue_items (item_id, project_id, pr_number, state, updated_at_ms, body_json)
             VALUES ('mq-good', 'proj-1', 42, 'queued', 5000, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO merge_queue_items (item_id, project_id, pr_number, state, updated_at_ms, body_json)
             VALUES ('mq-stub', '', 0, 'queued', 5000, '{}')",
            [],
        )
        .unwrap();
        // 2. Seed audit rows: denied JSON, allowed JSON, and malformed JSON (must not abort!).
        conn.execute(
            "INSERT INTO audit (at_ms, actor_json, action, allowed, detail_json)
             VALUES (1000, '{\"id\":\"bob\"}', 'run.start', 1, '{\"allowed\":false,\"reason\":\"policy\"}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audit (at_ms, actor_json, action, allowed, detail_json)
             VALUES (1001, '{\"id\":\"bob\"}', 'run.start', 1, '{\"allowed\":true}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audit (at_ms, actor_json, action, allowed, detail_json)
             VALUES (1002, '{\"id\":\"bob\"}', 'run.start', 1, '{not valid json')",
            [],
        )
        .unwrap();
        // 3. Seed a run with zeroed metrics and events to backfill.
        conn.execute(
            "INSERT INTO runs (run_id, workflow, status, last_seq, created_at_ms, updated_at_ms, project_id, reroutes, open_findings, confined, untrusted_gated, engine_faults, weighted_tokens, cache_read_tokens)
             VALUES ('run-m', 'wf', 'running', 4, 1000, 1004, 'default', 0, 0, 1, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        for (seq, kind, body) in [
            (
                1i64,
                "run_created",
                r#"{"kind":"run_created","config":{"sandbox_external":true}}"#,
            ),
            (2, "node_routed", r#"{"kind":"node_routed"}"#),
            (
                3,
                "decision_opened",
                r#"{"kind":"decision_opened","decision":"d1","node":"untrusted-entry"}"#,
            ),
            (
                4,
                "turn_finished",
                r#"{"kind":"turn_finished","usage":{"weighted_tokens":1500,"cache_read":300}}"#,
            ),
            (5, "engine_fault", r#"{"kind":"engine_fault"}"#),
        ] {
            conn.execute(
                "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
                 VALUES ('run-m', ?1, 1000, ?2, '{}', ?3)",
                params![seq, kind, body],
            )
            .unwrap();
        }

        migrate(&mut conn, None).expect("migration 8 backfills cleanly");

        // Verify merge_queue_items: mq-good reconstructed as valid MergeQueueItem JSON; mq-stub quarantined.
        let mq_good_json: String = conn
            .query_row(
                "SELECT body_json FROM merge_queue_items WHERE item_id = 'mq-good'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let parsed: yunta_domain::merge_queue::MergeQueueItem =
            serde_json::from_str(&mq_good_json).expect("reconstructed MergeQueueItem must parse");
        assert_eq!(parsed.pr_number, 42);
        assert_eq!(parsed.project_id, "proj-1");
        let stub_exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM merge_queue_items WHERE item_id = 'mq-stub'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert!(stub_exists.is_none());

        // Verify audit.allowed backfill.
        let denied_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM audit WHERE allowed = 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(denied_count, 1);

        // Verify runs metrics backfill.
        let metrics: (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT confined, untrusted_gated, engine_faults, cache_read_tokens
                 FROM runs WHERE run_id = 'run-m'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(metrics, (0, 1, 1, 300));
    }

    #[test]
    fn projection_version_thresholds_and_newer_database_checks() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, None).unwrap();

        // 0 -> 1 runs additive backfill and stamps version without triggering rebuild.
        assert!(!check_and_advance_sqlite_projection_version_for(&mut conn, 1, 50_000).unwrap());
        assert_eq!(read_projection_version(&conn).unwrap(), 1);

        // Insert 3 dummy events.
        for seq in 1i64..=3 {
            conn.execute(
                "INSERT INTO events (run_id, seq, at_ms, kind, actor_json, body_json)
                 VALUES ('r1', ?1, 1000, 'note', '{}', '{}')",
                [seq],
            )
            .unwrap();
        }

        // 1 -> 2 with threshold 5 -> returns Ok(true) (auto-rebuild).
        assert!(check_and_advance_sqlite_projection_version_for(&mut conn, 2, 5).unwrap());

        // 1 -> 2 with threshold 2 -> returns MaintenanceRequired { pending_rebuild_events: 3 }.
        let err = check_and_advance_sqlite_projection_version_for(&mut conn, 2, 2).unwrap_err();
        assert!(matches!(
            err,
            StoreError::MaintenanceRequired {
                pending_rebuild_events: 3,
                ..
            }
        ));

        // stored > target -> NewerDatabase.
        write_projection_version(&conn, 5).unwrap();
        let err =
            check_and_advance_sqlite_projection_version_for(&mut conn, 2, 50_000).unwrap_err();
        assert!(matches!(
            err,
            StoreError::NewerDatabase {
                found: 5,
                supported: 2
            }
        ));
    }

    #[test]
    fn verify_sqlite_database_file_accepts_healthy_pre_upgrade_and_rejects_drifted_or_tampered() {
        let dir = tempfile::tempdir().unwrap();
        // Healthy schema-6 backup must pass version-aware verification.
        let healthy6 = dir.path().join("healthy6.db");
        {
            let conn = Connection::open(&healthy6).unwrap();
            for (idx, parts) in MIGRATION_SQL_PARTS.iter().take(6).enumerate() {
                let joined = parts.concat();
                conn.execute_batch(&joined).unwrap();
                let num = idx + 1;
                conn.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    [
                        format!("migration_checksum_{num}"),
                        migration_checksum_parts(parts),
                    ],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '6')",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 6i64).unwrap();
        }
        crate::server_state::verify_sqlite_database_file(&healthy6)
            .expect("healthy schema-6 backup must verify cleanly");

        // Structurally drifted schema-6 backup must be rejected with SchemaDrift.
        let drifted6 = dir.path().join("drifted6.db");
        std::fs::copy(&healthy6, &drifted6).unwrap();
        {
            let conn = Connection::open(&drifted6).unwrap();
            conn.execute_batch("ALTER TABLE run_starters DROP COLUMN project_id;")
                .unwrap();
        }
        let err = crate::server_state::verify_sqlite_database_file(&drifted6).unwrap_err();
        assert!(matches!(err, StoreError::SchemaDrift { .. }));

        // Tampered checksum backup must be rejected with ChecksumMismatch.
        let tampered6 = dir.path().join("tampered6.db");
        std::fs::copy(&healthy6, &tampered6).unwrap();
        {
            let conn = Connection::open(&tampered6).unwrap();
            conn.execute(
                "UPDATE meta SET value = 'bad' WHERE key = 'migration_checksum_1'",
                [],
            )
            .unwrap();
        }
        let err = crate::server_state::verify_sqlite_database_file(&tampered6).unwrap_err();
        assert!(matches!(
            err,
            StoreError::ChecksumMismatch { migration: 1, .. }
        ));

        // Newer `PRAGMA user_version` even with stale `meta.schema_version` must fail closed.
        let newer_uv = dir.path().join("newer_uv.db");
        std::fs::copy(&healthy6, &newer_uv).unwrap();
        {
            let conn = Connection::open(&newer_uv).unwrap();
            conn.pragma_update(None, "user_version", i64::from(SCHEMA_VERSION + 2))
                .unwrap();
        }
        let err = crate::server_state::verify_sqlite_database_file(&newer_uv).unwrap_err();
        assert!(matches!(
            err,
            StoreError::NewerDatabase {
                found,
                supported: SCHEMA_VERSION,
            } if found == SCHEMA_VERSION + 2
        ));
    }

    #[test]
    fn apply_sqlite_maintenance_steps_repairs_clears_policy_and_rolls_back_on_error() {
        use crate::traits::EventStore;
        use yunta_domain::event::{Actor, Event, EventBody, Surface};
        use yunta_domain::id::{Digest, ProjectId, RunId, Seq, Timestamp, WorkflowName};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("maint.db");
        {
            let store = crate::sqlite::SqliteStore::open(&db_path).unwrap();
            store
                .save_policy_bundle_json(r#"{"version":1}"#, 1000)
                .unwrap();
            let run = RunId::from_parts(1_760_000_000_000, 1);
            store
                .append(&Event {
                    run: run.clone(),
                    seq: Seq::FIRST,
                    at: Timestamp::from_millis(1_760_000_000_000),
                    actor: Actor::person("alice", Surface::Cli),
                    body: EventBody::RunCreated {
                        target: None,
                        project: ProjectId::example(),
                        workflow: WorkflowName::parse("smoke").unwrap(),
                        workflow_digest: Digest::of_bytes(b"wf"),
                        config: Box::default(),
                        base_sha: "abc".into(),
                        inputs: std::collections::BTreeMap::new(),
                        given_gates: std::collections::BTreeMap::new(),
                        work_item_fingerprint: None,
                        effective_level: None,
                        spend_project: Some("payments".into()),
                        ask_always: false,
                        agent_profile_overrides: std::collections::BTreeMap::new(),
                        models: Default::default(),
                        merge_repair_item_id: None,
                        workflow_pack: None,
                        workflow_pack_digest: None,
                        project_config_blob: None,
                        remote_caller: false,
                    },
                })
                .unwrap();
            store
                .append(&Event {
                    run,
                    seq: Seq::new(2).unwrap(),
                    at: Timestamp::from_millis(1_760_000_000_001),
                    actor: Actor::engine(),
                    body: EventBody::RunFinished {
                        outcome: yunta_domain::event::RunOutcome::Delivered,
                        receipt: Digest::of_bytes(b"rcpt"),
                    },
                })
                .unwrap();
        }
        // Cleanly closed WAL DB inspected read-only must not create `-shm` or `-wal` sidecars.
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let mut shm_os = db_path.as_os_str().to_os_string();
        shm_os.push("-shm");
        let _ = std::fs::remove_file(PathBuf::from(&wal_os));
        let _ = std::fs::remove_file(PathBuf::from(&shm_os));
        let clean_report = inspect_sqlite_readonly(&db_path).unwrap();
        assert_eq!(clean_report.event_count, 2);
        assert!(!PathBuf::from(&wal_os).exists());
        assert!(!PathBuf::from(&shm_os).exists());

        // Introduce additive drift on tokens.local_person.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("ALTER TABLE tokens DROP COLUMN local_person;")
                .unwrap();
        }

        // Partial policy-only recovery succeeds even while schema drift still exists!
        let partial = apply_sqlite_maintenance_steps(
            &db_path,
            SqliteMaintenanceRequest {
                repair_or_upgrade_schema: false,
                rebuild_projections: false,
                clear_policy_state: true,
            },
        )
        .expect("partial policy recovery succeeds despite separate schema drift");
        assert!(partial.cleared_policy_state);

        // Full schema repair + projection rebuild reports the actual replayed event count (2),
        // not waiting_runs (0).
        let outcome = apply_sqlite_maintenance_steps(
            &db_path,
            SqliteMaintenanceRequest {
                repair_or_upgrade_schema: true,
                rebuild_projections: true,
                clear_policy_state: false,
            },
        )
        .expect("maintenance steps succeed");
        assert!(outcome.backup_path.is_some());
        assert_eq!(outcome.rebuilt_events, Some(2));

        let report = inspect_sqlite_readonly(&db_path).unwrap();
        assert!(report.schema_drift.is_none());
        assert!(report.policy_bundle_json.is_none());

        // Non-additive drift must fail and roll back cleanly from backup.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TABLE runs; CREATE TABLE runs (run_id TEXT PRIMARY KEY);")
                .unwrap();
        }
        let err = apply_sqlite_maintenance_steps(
            &db_path,
            SqliteMaintenanceRequest {
                repair_or_upgrade_schema: true,
                rebuild_projections: false,
                clear_policy_state: false,
            },
        )
        .unwrap_err();
        assert!(matches!(err, StoreError::Migration(_)));
    }

    #[test]
    fn migration_9_schedule_queue_backfill_preserves_single_project_and_quarantines_multi_project()
    {
        // Case 1: Single-project schema-8 database (`default` only) provably attributes pre-upgrade
        // deferred `schedule_queue` slots to `('default', 1)`.
        let tmp_single = tempfile::tempdir().unwrap();
        let db_single = tmp_single.path().join("single.db");
        {
            let mut conn = Connection::open(&db_single).unwrap();
            sqlite_migrations().to_version(&mut conn, 8).unwrap();
            conn.execute(
                "INSERT INTO schedules (id, project_id, spec_json) VALUES ('nightly', 'default', '{\"name\":\"nightly\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO schedule_queue (schedule_name, fire_at_ms, queued_at_ms) VALUES ('nightly', 1000, 1005)",
                [],
            )
            .unwrap();
            sqlite_migrations().to_latest(&mut conn).unwrap();
            let (proj, sched_gen): (String, i64) = conn
                .query_row(
                    "SELECT project_id, schedule_generation FROM schedule_queue WHERE schedule_name = 'nightly'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(proj, "default");
            assert_eq!(sched_gen, 1);
        }

        // Case 2: Multi-project schema-8 database leaves pre-upgrade `schedule_queue` rows at
        // `schedule_generation = 0` so drain discards ambiguously owned slots instead of firing
        // under the wrong project.
        let tmp_multi = tempfile::tempdir().unwrap();
        let db_multi = tmp_multi.path().join("multi.db");
        {
            let mut conn = Connection::open(&db_multi).unwrap();
            sqlite_migrations().to_version(&mut conn, 8).unwrap();
            conn.execute(
                "INSERT INTO projects (project_id, slug, origin) VALUES ('proj-a', 'proj-a', '/tmp/proj-a')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO schedules (id, project_id, spec_json) VALUES ('nightly', 'default', '{\"name\":\"nightly\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO schedule_queue (schedule_name, fire_at_ms, queued_at_ms) VALUES ('nightly', 2000, 2005)",
                [],
            )
            .unwrap();
            sqlite_migrations().to_latest(&mut conn).unwrap();
            let sched_gen: i64 = conn
                .query_row(
                    "SELECT schedule_generation FROM schedule_queue WHERE schedule_name = 'nightly'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                sched_gen, 0,
                "multi-project pre-upgrade schedule_queue rows must stay unverified (generation 0)"
            );
        }

        // Case 3: Pre-migration un-namespaced `incidents` rows backed by `run_starters` are scoped to
        // `proj:<project_id>:<fingerprint>`, while orphaned rows without a starter stay isolated.
        let tmp_inc = tempfile::tempdir().unwrap();
        let db_inc = tmp_inc.path().join("incidents.db");
        {
            let mut conn = Connection::open(&db_inc).unwrap();
            sqlite_migrations().to_version(&mut conn, 8).unwrap();
            conn.execute(
                "INSERT INTO run_starters (run_id, actor_id, project_id, created_at_ms)
                 VALUES ('01HF7YAT000000000000000001', 'alice', 'proj-a', 1000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO incidents (fingerprint, active_run_id, occurrence_count, cooldown_until_ms)
                 VALUES ('fp-owned', '01HF7YAT000000000000000001', 2, 999999),
                        ('fp-orphan', '01HF7YAT000000000000000099', 1, 999999)",
                [],
            )
            .unwrap();
            sqlite_migrations().to_version(&mut conn, 9).unwrap();
            let fps: Vec<String> = {
                let mut stmt = conn
                    .prepare("SELECT fingerprint FROM incidents ORDER BY fingerprint ASC")
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            assert!(
                fps.contains(&"proj:proj-a:fp-owned".to_string()),
                "owned pre-migration incident must be backfilled under its project namespace: {fps:?}"
            );
            assert!(
                fps.contains(&"fp-orphan".to_string()),
                "unowned pre-migration incident must stay unmatchable by scoped lookups: {fps:?}"
            );
        }
    }
}
