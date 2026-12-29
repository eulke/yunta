//! Durable SQLite persistence for server-managed operational state:
//! hashed bearer tokens, protocol audit logs, registered projects, schedules
//! and idempotent firing slots, webhook endpoints and delivery outbox,
//! run starters, signed organization policy bundles, UTC spend buckets,
//! incremental run state snapshots, and SQLite integrity verification.

use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use yunta_domain::bridges::AccountLink;
use yunta_domain::event::{Actor, Event};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{BridgeName, RunId, Seq, Timestamp};
use yunta_domain::project_limit::LimitPeriod;
use yunta_domain::spend::Used;

use crate::migrations::{
    verify_recorded_checksums, verify_sqlite_schema_contract_for_version, PROJECTION_VERSION,
    SCHEMA_VERSION,
};
use crate::spend::{used_in_row, used_to_columns};
use crate::sqlite::{deserialize_event_body, SqliteStore};
use crate::traits::StoreError;

/// A row of `identity_mappings`, or `None` for one under a name that no bridge can have.
pub(crate) fn account_link(
    (bridge, account, subject): (String, String, String),
) -> Option<AccountLink> {
    Some(AccountLink {
        bridge: BridgeName::parse(&bridge).ok()?,
        account,
        subject,
    })
}

/// Durable bearer/web/gate_link token row persisted in the `tokens` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedTokenRow {
    pub id: String,
    pub name: String,
    pub hash_hex: String,
    pub role: String,
    pub project: Option<String>,
    pub purpose: String,
    pub revoked: bool,
    pub used_once: bool,
    pub local_person: bool,
    pub expires_at_ms: Option<i64>,
}

/// Durable protocol audit row persisted in the `audit` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAuditRow {
    pub seq: u64,
    pub at_ms: i64,
    pub actor_id: String,
    pub method: String,
    pub detail_json: String,
}

/// Durable webhook receiver configuration persisted in the `webhooks` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWebhookRow {
    pub name: String,
    pub url: String,
    pub secret: String,
    pub failed_deliveries: u64,
}

/// Durable raw public event row queried from `public_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPublicEventRow {
    pub position: u64,
    pub at_ms: i64,
    pub kind: String,
    pub run_id: String,
    pub body_json: String,
}

/// Durable pending or dead-lettered webhook delivery row from `outbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedOutboxDelivery {
    pub id: i64,
    pub webhook_name: String,
    pub event_position: u64,
    pub topic: String,
    pub payload: String,
    pub created_at_ms: i64,
    pub attempts: u32,
    pub next_attempt_at_ms: i64,
    pub status: String,
    pub last_error: Option<String>,
}

/// Durable queued schedule slot awaiting completion of a prior overlapping run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedScheduleSlot {
    pub id: i64,
    pub schedule_name: String,
    pub project_id: String,
    pub schedule_generation: i64,
    pub fire_at_ms: i64,
    pub queued_at_ms: i64,
}

/// Outcome of atomically authorizing a schedule's owning project and claiming a firing slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimScheduleSlotResult {
    /// No schedule exists under the requested name.
    NotFound,
    /// Schedule exists but belongs to a different project than the authorized scope.
    ForbiddenOwner(String),
    /// Schedule generation advanced concurrently (for example due to ownership reassignment).
    StaleGeneration,
    /// `(schedule_name, fire_at_ms)` was already claimed.
    AlreadyClaimed,
    /// Slot newly claimed inside the same transaction as ownership verification.
    Claimed {
        project_id: String,
        spec_json: String,
        generation: i64,
    },
}

/// Validates that `spec_json`'s optional `"project"` metadata agrees with the authoritative
/// `project_id` column and returns an updated `spec_json` advancing `last_fired_ms` to at least
/// `fire_at_ms`. Returns `Ok(None)` when the serialized metadata disagrees with `project_id`.
pub(crate) fn advance_schedule_spec_last_fired(
    spec_json: &str,
    project_id: &str,
    fire_at_ms: i64,
) -> Result<Option<String>, StoreError> {
    let mut val: serde_json::Value = serde_json::from_str(spec_json)?;
    let Some(obj) = val.as_object_mut() else {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "schedule specification JSON must be an object",
        )));
    };
    if let Some(meta_proj) = obj
        .get("project")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if meta_proj != project_id {
            return Ok(None);
        }
    }
    obj.insert(
        "project".to_string(),
        serde_json::Value::String(project_id.to_string()),
    );
    let next_fired = obj
        .get("last_fired_ms")
        .and_then(serde_json::Value::as_i64)
        .map_or(fire_at_ms, |prev| prev.max(fire_at_ms));
    obj.insert("last_fired_ms".to_string(), serde_json::json!(next_fired));
    Ok(Some(serde_json::to_string(&val)?))
}

/// Normalizes schedule JSON inside an upsert transaction so concurrent claims can never regress
/// `last_fired_ms` on same-project edits, while project reassignment explicitly resets
/// `last_fired_ms` so the new owning project starts cleanly.
pub(crate) fn merge_schedule_spec_on_upsert(
    existing_spec_json: Option<&str>,
    same_project: bool,
    incoming_spec_json: &str,
    project_id: &str,
) -> Result<String, StoreError> {
    let mut val: serde_json::Value = serde_json::from_str(incoming_spec_json)?;
    let Some(obj) = val.as_object_mut() else {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "schedule specification JSON must be an object",
        )));
    };
    obj.insert(
        "project".to_string(),
        serde_json::Value::String(project_id.to_string()),
    );
    if same_project {
        let existing_last = existing_spec_json
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|v| v.get("last_fired_ms").and_then(serde_json::Value::as_i64));
        let incoming_last = obj.get("last_fired_ms").and_then(serde_json::Value::as_i64);
        match (existing_last, incoming_last) {
            (Some(a), Some(b)) => {
                obj.insert("last_fired_ms".to_string(), serde_json::json!(a.max(b)));
            }
            (Some(a), None) => {
                obj.insert("last_fired_ms".to_string(), serde_json::json!(a));
            }
            (None, Some(b)) => {
                obj.insert("last_fired_ms".to_string(), serde_json::json!(b));
            }
            (None, None) => {}
        }
    } else if existing_spec_json.is_some() {
        obj.insert("last_fired_ms".to_string(), serde_json::Value::Null);
    }
    Ok(serde_json::to_string(&val)?)
}

/// Outcome of atomically authorizing a schedule's owning project, evaluating overlap policy
/// against live runs and in-flight starting firings, and claiming/reserving a firing slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitScheduleSlotResult {
    /// No schedule exists under the requested name.
    NotFound,
    /// Schedule exists but belongs to a different project than the authorized scope.
    ForbiddenOwner(String),
    /// Schedule generation advanced concurrently (for example due to ownership reassignment).
    StaleGeneration,
    /// `(schedule_name, fire_at_ms)` was already claimed.
    AlreadyClaimed,
    /// Overlap policy `skip` suppressed the firing because a live or starting run exists.
    Skipped {
        project_id: String,
        spec_json: String,
        generation: i64,
    },
    /// Overlap policy `queue` deferred the firing into `schedule_queue`.
    Queued {
        project_id: String,
        spec_json: String,
        generation: i64,
    },
    /// Firing slot claimed and durably reserved (including a crash-recoverable `schedule_queue`
    /// row) with deterministic `run_id`.
    Reserved {
        project_id: String,
        spec_json: String,
        generation: i64,
        run_id: String,
        queue_slot_id: i64,
    },
}

/// Extracts `(workflow_name, overlap_mode)` from serialized schedule specification JSON.
pub(crate) fn extract_schedule_workflow_and_overlap(spec_json: &str) -> (String, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(spec_json) else {
        return (String::new(), "allow".to_string());
    };
    let workflow = val
        .get("workflow")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let overlap = val
        .get("overlap")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("allow")
        .to_string();
    (workflow, overlap)
}

/// Outcome of reserving a deferred `schedule_queue` firing for exactly-once execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferredScheduleReservation {
    /// Durable `run_id` reserved for this `(schedule_name, fire_at_ms)` firing.
    Reserved(String),
    /// Run was already created and persisted; the queued slot has been atomically removed.
    AlreadyStarted(String),
    /// Another live or starting run for the same `(project, workflow)` holds the overlap slot.
    Busy,
    /// Queue slot was already removed, or schedule ownership/generation no longer matches.
    Stale,
}

/// Durable hashed browser web session row persisted in `web_sessions` (never stores raw cookie secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWebSessionRow {
    pub session_hash: String,
    pub auth_json: String,
    pub created_at_ms: i64,
    pub last_active_ms: i64,
    pub expires_at_ms: i64,
}

/// Durable remote workflow edit draft PR row persisted in `workflow_draft_prs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWorkflowDraftPr {
    pub project_id: String,
    pub workflow_name: String,
    pub branch_name: String,
    pub pr_number: u64,
    pub revision: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub pending_head_sha: String,
    pub updated_at_ms: i64,
}

/// Durable short-lived OIDC PKCE login state persisted in `oidc_pending_logins` for multi-pod login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedOidcPendingLogin {
    pub state_hash: String,
    pub code_verifier: String,
    pub redirect_uri: String,
    pub next_path: String,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Verifies read-only that the SQLite database file at `path` passes
/// `PRAGMA integrity_check` and contains a valid Yunta schema (`meta`, `events`,
/// and a supported `schema_version`).
pub fn verify_sqlite_database_file(path: &Path) -> Result<(), StoreError> {
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "database file is empty (0 bytes)",
        )));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    run_integrity_check(&conn)?;

    let has_events: Option<String> = conn
        .prepare_cached("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'events'")?
        .query_row([], |r| r.get(0))
        .optional()?;
    if has_events.is_none() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "database is missing required Yunta `events` table",
        )));
    }
    let version_raw: Option<String> = conn
        .prepare_cached("SELECT value FROM meta WHERE key = 'schema_version'")?
        .query_row([], |r| r.get(0))
        .optional()?;
    let meta_version: u32 = version_raw
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "database is missing a valid `meta.schema_version` entry",
            ))
        })?;
    let user_version = crate::migrations::read_user_version(&conn)?;
    let version = meta_version.max(user_version);
    if version == 0 {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "database has invalid schema version 0",
        )));
    }
    if version > SCHEMA_VERSION {
        return Err(StoreError::NewerDatabase {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    verify_recorded_checksums(&conn, version)?;
    verify_sqlite_schema_contract_for_version(&conn, version)?;
    Ok(())
}

fn run_integrity_check(conn: &Connection) -> Result<(), StoreError> {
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

pub(crate) const WORKSPACE_HEAD: &str = "SELECT revision, body FROM workspace_events
    WHERE stream = $1 ORDER BY revision DESC LIMIT 1";

pub(crate) const WORKSPACE_ITEMS: &str = "SELECT body FROM workspace_events JOIN (
    SELECT stream, MAX(revision) AS revision FROM workspace_events
    WHERE stream LIKE 'item:%' GROUP BY stream
) AS heads USING (stream, revision) ORDER BY stream";

pub(crate) const APPEND_WORKSPACE_EVENT: &str =
    "INSERT INTO workspace_events (stream, revision, body)
    SELECT $1, $2, $3 WHERE $2 = (
        SELECT COALESCE(MAX(revision), 0) + 1 FROM workspace_events WHERE stream = $1
    ) ON CONFLICT (stream, revision) DO NOTHING";

impl SqliteStore {
    pub fn workspace_head(&self, stream: &str) -> Result<Option<(i64, String)>, StoreError> {
        let conn = self.lock_reader()?;
        let row = conn
            .prepare_cached(WORKSPACE_HEAD)?
            .query_row([stream], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        Ok(row)
    }

    pub fn workspace_items(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock_reader()?;
        let mut stmt = conn.prepare_cached(WORKSPACE_ITEMS)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        let out = rows.collect::<Result<_, _>>()?;
        Ok(out)
    }

    pub fn append_workspace_event(
        &self,
        stream: &str,
        revision: i64,
        body: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let inserted = conn
            .prepare_cached(APPEND_WORKSPACE_EVENT)?
            .execute(rusqlite::params![stream, revision, body])?
            == 1;
        Ok(inserted)
    }

    /// Runs `PRAGMA integrity_check` on the live SQLite connection.
    pub fn verify_integrity(&self) -> Result<(), StoreError> {
        let conn = self.lock()?;
        run_integrity_check(&conn)
    }

    // -------------------------------------------------------------------------
    // Run snapshots & incremental replay
    // -------------------------------------------------------------------------

    /// Persists the folded [`RunState`] snapshot for `run_id` at `state.last_seq`.
    pub fn save_run_snapshot(&self, run_id: &RunId, state: &RunState) -> Result<(), StoreError> {
        let conn = self.lock()?;
        let state_json = serde_json::to_string(state)?;
        let snap_ver = i64::from(PROJECTION_VERSION);
        conn.prepare_cached(
            "INSERT INTO run_snapshots (run_id, seq, state_json, snapshot_version)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
               seq = excluded.seq,
               state_json = excluded.state_json,
               snapshot_version = excluded.snapshot_version
             WHERE excluded.seq >= run_snapshots.seq
                OR run_snapshots.snapshot_version != excluded.snapshot_version",
        )?
        .execute(params![
            run_id.as_str(),
            i64::try_from(state.last_seq).unwrap_or(0),
            state_json,
            snap_ver,
        ])?;
        Ok(())
    }

    /// Loads the latest persisted [`RunState`] snapshot for `run_id`, if present and
    /// matching [`PROJECTION_VERSION`]. Stale or unparseable snapshots return `Ok(None)`
    /// so callers fall back cleanly to full replay from `events`.
    pub fn load_run_snapshot(&self, run_id: &RunId) -> Result<Option<RunState>, StoreError> {
        let conn = self.lock()?;
        run_snapshot(&conn, run_id)
    }

    /// Reads events for `run` strictly after `after_seq`, ordered by `seq ASC`.
    pub fn events_for_run_after(
        &self,
        run: &RunId,
        after_seq: u64,
    ) -> Result<Vec<Event>, StoreError> {
        let conn = self.lock()?;
        events_after(&conn, run, after_seq)
    }

    /// Reads one paginated slice of events for `run` strictly after `after_seq`, ordered by
    /// `seq ASC`. When `limit` is `Some(n)`, queries `LIMIT n + 1` in SQL and returns
    /// `(events, has_more)`; when `limit` is `None`, returns all events after `after_seq`.
    pub fn events_for_run_page(
        &self,
        run: &RunId,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<(Vec<Event>, bool), StoreError> {
        let Some(lim) = limit else {
            return Ok((self.events_for_run_after(run, after_seq)?, false));
        };
        let fetch = i64::try_from(lim.saturating_add(1)).unwrap_or(i64::MAX);
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT seq, at_ms, actor_json, body_json
             FROM events WHERE run_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                run.as_str(),
                i64::try_from(after_seq).unwrap_or(i64::MAX),
                fetch,
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        let mut out = Vec::with_capacity(lim.min(256));
        for row in rows {
            let (seq_i, at_ms, actor_json, body_json) = row?;
            let seq = Seq::new(u64::try_from(seq_i).unwrap_or(1))?;
            let actor: Actor = serde_json::from_str(&actor_json)?;
            let body = deserialize_event_body(&body_json)?;
            out.push(Event {
                run: run.clone(),
                seq,
                at: Timestamp::from_millis(at_ms),
                actor,
                body,
            });
        }
        let has_more = out.len() > lim;
        if has_more {
            out.truncate(lim);
        }
        Ok((out, has_more))
    }

    // -------------------------------------------------------------------------
    // Tokens
    // -------------------------------------------------------------------------

    /// Inserts a newly created hashed token record into `tokens`.
    pub fn insert_token(&self, row: &PersistedTokenRow) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO tokens
             (token_id, subject, purpose, expires_at_ms, hash_hex, role, project_id, revoked, used_once, local_person)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?
        .execute(params![
            row.id,
            row.name,
            row.purpose,
            row.expires_at_ms,
            row.hash_hex,
            row.role,
            row.project,
            i64::from(row.revoked),
            i64::from(row.used_once),
            i64::from(row.local_person),
        ])?;
        Ok(())
    }

    /// Lists all persisted tokens ordered by `token_id ASC`.
    pub fn list_tokens(&self) -> Result<Vec<PersistedTokenRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT token_id, subject, hash_hex, role, project_id, purpose, revoked, used_once, local_person, expires_at_ms
             FROM tokens ORDER BY token_id ASC",
        )?;
        let rows = stmt.query_map([], map_token_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Finds a persisted token by its SHA-256 `hash_hex`.
    pub fn find_token_by_hash(
        &self,
        hash_hex: &str,
    ) -> Result<Option<PersistedTokenRow>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached(
                "SELECT token_id, subject, hash_hex, role, project_id, purpose, revoked, used_once, local_person, expires_at_ms
                 FROM tokens WHERE hash_hex = ?1",
            )?
            .query_row([hash_hex], map_token_row)
            .optional()?;
        Ok(row)
    }

    /// Marks token `id` revoked; returns `false` if no token matches `id`.
    pub fn revoke_token(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached("UPDATE tokens SET revoked = 1 WHERE token_id = ?1")?
            .execute([id])?;
        Ok(changed > 0)
    }

    /// Atomically marks single-use token `id` spent, returning `false` if already spent, revoked, or missing.
    pub fn mark_token_used_once(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "UPDATE tokens SET used_once = 1 WHERE token_id = ?1 AND used_once = 0 AND revoked = 0",
            )?
            .execute([id])?;
        Ok(changed > 0)
    }

    /// Returns the highest numeric suffix across `tok-<N>` ids so fresh tokens never collide across restarts.
    pub fn max_token_seq(&self) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached("SELECT token_id FROM tokens")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut max_n = 0u64;
        for row in rows {
            let id = row?;
            if let Some(suffix) = id.strip_prefix("tok-") {
                if let Ok(n) = suffix.parse::<u64>() {
                    max_n = max_n.max(n);
                }
            }
        }
        Ok(max_n)
    }

    // -------------------------------------------------------------------------
    // Audit log
    // -------------------------------------------------------------------------

    /// Appends a batch of protocol audit records inside one immediate SQLite transaction.
    pub fn append_audit_batch(
        &self,
        rows: &[(i64, String, String, String)],
    ) -> Result<(), StoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO audit (at_ms, actor_json, action, detail_json, allowed)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (at_ms, actor_id, method, detail_json) in rows {
                let allowed = serde_json::from_str::<serde_json::Value>(detail_json)
                    .ok()
                    .and_then(|v| v.get("allowed").and_then(serde_json::Value::as_bool))
                    .unwrap_or(true);
                let allowed_i = i64::from(allowed);
                stmt.execute(params![at_ms, actor_id, method, detail_json, allowed_i])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Lists persisted audit rows strictly after `since_seq`, ordered by `id ASC`.
    pub fn list_audit_since(
        &self,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<PersistedAuditRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, at_ms, actor_json, action, detail_json
             FROM audit WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                i64::try_from(since_seq).unwrap_or(i64::MAX),
                i64::try_from(limit).unwrap_or(200),
            ],
            |r| {
                Ok(PersistedAuditRow {
                    seq: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                    at_ms: r.get(1)?,
                    actor_id: r.get(2)?,
                    method: r.get(3)?,
                    detail_json: r.get(4)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    // -------------------------------------------------------------------------
    // Projects registry
    // -------------------------------------------------------------------------

    /// Lists all registered `(project_id, origin)` entries ordered by `project_id ASC`.
    pub fn list_projects(&self) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare_cached("SELECT project_id, origin FROM projects ORDER BY project_id ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Registers or updates one project entry in `projects`.
    pub fn upsert_project(&self, name: &str, origin: &str) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO projects (project_id, slug, origin)
             VALUES (?1, ?1, ?2)
             ON CONFLICT(project_id) DO UPDATE SET
               slug = excluded.slug,
               origin = excluded.origin",
        )?
        .execute(params![name, origin])?;
        Ok(())
    }

    /// Removes a registered project by name; returns `false` if not found.
    pub fn remove_project(&self, name: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached("DELETE FROM projects WHERE project_id = ?1")?
            .execute([name])?;
        Ok(changed > 0)
    }

    /// Looks up one registered project's path/URL origin.
    pub fn get_project(&self, name: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let origin = conn
            .prepare_cached("SELECT origin FROM projects WHERE project_id = ?1")?
            .query_row([name], |r| r.get(0))
            .optional()?;
        Ok(origin)
    }

    // -------------------------------------------------------------------------
    // Schedules, idempotent firings, and overlap queue
    // -------------------------------------------------------------------------

    /// Lists all persisted `(schedule_name, spec_json)` rows ordered by `id ASC`.
    pub fn list_schedules(&self) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare_cached("SELECT id, spec_json FROM schedules ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Lists all persisted `(schedule_name, project_id, spec_json)` rows ordered by `id ASC`.
    pub fn list_schedules_with_project(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare_cached("SELECT id, project_id, spec_json FROM schedules ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Lists all persisted `(schedule_name, project_id, spec_json, generation)` rows ordered by `id ASC`.
    pub fn list_schedules_with_project_and_generation(
        &self,
    ) -> Result<Vec<(String, String, String, i64)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, project_id, spec_json, generation FROM schedules ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Returns the stored owning `project_id` for schedule `name` without decoding `spec_json`,
    /// so unreadable rows never disappear from authorization checks.
    pub fn get_schedule_owner(&self, name: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached("SELECT project_id FROM schedules WHERE id = ?1")?
            .query_row([name], |r| r.get::<_, String>(0))
            .optional()?;
        Ok(row)
    }

    /// Returns `(project_id, spec_json, generation)` for schedule `name`, if present.
    pub fn get_schedule_with_generation(
        &self,
        name: &str,
    ) -> Result<Option<(String, String, i64)>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached(
                "SELECT project_id, spec_json, generation FROM schedules WHERE id = ?1",
            )?
            .query_row([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        Ok(row)
    }

    /// Inserts or replaces a schedule specification in `schedules`, invalidating pending deferred
    /// overlap slots and advancing `generation` whenever ownership changes projects.
    pub fn upsert_schedule(
        &self,
        name: &str,
        project_id: &str,
        spec_json: &str,
    ) -> Result<(), StoreError> {
        self.upsert_schedule_scoped(name, project_id, None, spec_json)
            .map(|_| ())
    }

    /// Atomically upserts schedule `name`, refusing with `Ok(None)` if an existing row is owned
    /// by a project other than `allowed_project` (when `allowed_project` is `Some`). Inside the
    /// same transaction, preserves the highest `last_fired_ms` on same-project edits, and advances
    /// `generation`, resets `last_fired_ms`, and deletes pending `schedule_queue` slots whenever
    /// ownership changes projects. Returns `Ok(Some(persisted_spec_json))` on success.
    pub fn upsert_schedule_scoped(
        &self,
        name: &str,
        project_id: &str,
        allowed_project: Option<&str>,
        spec_json: &str,
    ) -> Result<Option<String>, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, i64)> = tx
            .prepare_cached(
                "SELECT project_id, spec_json, generation FROM schedules WHERE id = ?1",
            )?
            .query_row([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        if let Some(allowed) = allowed_project {
            if let Some((ref owner, _, _)) = existing {
                if owner != allowed {
                    return Ok(None);
                }
            }
        }
        let (same_project, next_generation, existing_spec) = match existing {
            Some((ref owner, ref prev_spec, cur_gen)) if owner != project_id => {
                tx.prepare_cached("DELETE FROM schedule_queue WHERE schedule_name = ?1")?
                    .execute([name])?;
                tx.prepare_cached(
                    "UPDATE schedule_firings SET status = 'failed'
                     WHERE schedule_name = ?1 AND status = 'starting'",
                )?
                .execute([name])?;
                (false, cur_gen.saturating_add(1), Some(prev_spec.as_str()))
            }
            Some((_, ref prev_spec, cur_gen)) => (true, cur_gen, Some(prev_spec.as_str())),
            None => (true, 1, None),
        };
        let merged_spec =
            merge_schedule_spec_on_upsert(existing_spec, same_project, spec_json, project_id)?;
        tx.prepare_cached(
            "INSERT INTO schedules (id, project_id, spec_json, generation)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               project_id = excluded.project_id,
               spec_json = excluded.spec_json,
               generation = excluded.generation",
        )?
        .execute(params![name, project_id, &merged_spec, next_generation])?;
        tx.commit()?;
        Ok(Some(merged_spec))
    }

    /// Removes a schedule and any pending queued slots for it; returns `false` if absent.
    pub fn remove_schedule(&self, name: &str) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached("DELETE FROM schedule_queue WHERE schedule_name = ?1")?
            .execute([name])?;
        tx.prepare_cached(
            "UPDATE schedule_firings SET status = 'failed'
             WHERE schedule_name = ?1 AND status = 'starting'",
        )?
        .execute([name])?;
        let changed = tx
            .prepare_cached("DELETE FROM schedules WHERE id = ?1")?
            .execute([name])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Atomically removes schedule `name` only when owned by `allowed_project` (when `Some`).
    /// Returns `Ok(Ok(true))` on delete, `Ok(Ok(false))` if absent, or `Ok(Err(owner_project))` on conflict.
    pub fn remove_schedule_scoped(
        &self,
        name: &str,
        allowed_project: Option<&str>,
    ) -> Result<Result<bool, String>, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing_owner: Option<String> = tx
            .prepare_cached("SELECT project_id FROM schedules WHERE id = ?1")?
            .query_row([name], |r| r.get(0))
            .optional()?;
        if let Some(allowed) = allowed_project {
            if let Some(ref owner) = existing_owner {
                if owner != allowed {
                    return Ok(Err(owner.clone()));
                }
            }
        }
        let changed = tx
            .prepare_cached(
                "DELETE FROM schedules WHERE id = ?1 AND (?2 IS NULL OR project_id = ?2)",
            )?
            .execute(params![name, allowed_project])?;
        if changed > 0 || (allowed_project.is_none() && existing_owner.is_none()) {
            tx.prepare_cached("DELETE FROM schedule_queue WHERE schedule_name = ?1")?
                .execute([name])?;
            tx.prepare_cached(
                "UPDATE schedule_firings SET status = 'failed'
                 WHERE schedule_name = ?1 AND status = 'starting'",
            )?
            .execute([name])?;
        }
        tx.commit()?;
        Ok(Ok(changed > 0))
    }

    /// Atomically claims `(schedule_name, fire_at_ms)` in `schedule_firings`.
    /// Returns `true` if newly claimed or `false` if that slot already fired before.
    pub fn claim_schedule_slot(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO schedule_firings (schedule_name, fire_at_ms, status)
                 VALUES (?1, ?2, 'claimed')",
            )?
            .execute(params![schedule_name, fire_at_ms])?;
        Ok(changed > 0)
    }

    /// Atomically verifies schedule existence, project ownership (when `allowed_project` is
    /// `Some`), and generation (when `expected_generation` is `Some`), claims
    /// `(schedule_name, fire_at_ms)`, and updates `last_fired_ms` inside a single write
    /// transaction so concurrent deletions, edits, or ownership changes can never be crossed.
    pub fn claim_schedule_slot_scoped(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<ClaimScheduleSlotResult, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, String, i64)> = tx
            .prepare_cached(
                "SELECT project_id, spec_json, generation FROM schedules WHERE id = ?1",
            )?
            .query_row([schedule_name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((project_id, spec_json, generation)) = row else {
            return Ok(ClaimScheduleSlotResult::NotFound);
        };
        if let Some(allowed) = allowed_project {
            if project_id != allowed {
                return Ok(ClaimScheduleSlotResult::ForbiddenOwner(project_id));
            }
        }
        if let Some(exp_gen) = expected_generation {
            if generation != exp_gen {
                return Ok(ClaimScheduleSlotResult::StaleGeneration);
            }
        }
        let Some(updated_spec_json) =
            advance_schedule_spec_last_fired(&spec_json, &project_id, fire_at_ms)?
        else {
            return Ok(ClaimScheduleSlotResult::ForbiddenOwner(project_id));
        };
        let changed = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO schedule_firings (schedule_name, fire_at_ms, status)
                 VALUES (?1, ?2, 'claimed')",
            )?
            .execute(params![schedule_name, fire_at_ms])?;
        if changed == 0 {
            return Ok(ClaimScheduleSlotResult::AlreadyClaimed);
        }
        tx.prepare_cached(
            "UPDATE schedules SET spec_json = ?2 WHERE id = ?1 AND project_id = ?3 AND generation = ?4",
        )?
        .execute(params![schedule_name, &updated_spec_json, &project_id, generation])?;
        tx.commit()?;
        Ok(ClaimScheduleSlotResult::Claimed {
            project_id,
            spec_json: updated_spec_json,
            generation,
        })
    }

    fn has_overlapping_schedule_run_in_tx(
        tx: &rusqlite::Transaction<'_>,
        project_id: &str,
        workflow: &str,
        exclude_slot: Option<(&str, i64)>,
    ) -> Result<bool, StoreError> {
        if workflow.is_empty() {
            return Ok(false);
        }
        let mut stmt = tx.prepare_cached(
            "SELECT 1 AS is_live, '' AS schedule_name, 0 AS fire_at_ms, '' AS spec_json
             FROM runs r
             LEFT JOIN run_starters rs ON rs.run_id = r.run_id
             WHERE r.workflow = ?1
               AND r.status NOT IN ('finished', 'closed')
               AND COALESCE(NULLIF(NULLIF(rs.project_id, ''), '01J00000000000000000000000'), 'default') = ?2
             UNION ALL
             SELECT 0 AS is_live, sf.schedule_name, sf.fire_at_ms, s.spec_json
             FROM schedule_firings sf
             JOIN schedule_queue sq
               ON sq.schedule_name = sf.schedule_name
              AND sq.fire_at_ms = sf.fire_at_ms
              AND sq.project_id = ?2
             JOIN schedules s
               ON s.id = sf.schedule_name
              AND s.project_id = sq.project_id
              AND s.generation = sq.schedule_generation
             WHERE sf.status = 'starting'",
        )?;
        let rows = stmt.query_map(params![workflow, project_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (is_live, s_name, s_fire, s_spec) = row?;
            if is_live != 0 {
                return Ok(true);
            }
            if let Some((ex_name, ex_fire)) = exclude_slot {
                if s_name == ex_name && s_fire == ex_fire {
                    continue;
                }
            }
            let (other_wf, _) = extract_schedule_workflow_and_overlap(&s_spec);
            if other_wf == workflow {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Atomically verifies schedule ownership/generation, evaluates overlap admission against
    /// live runs and in-flight starting firings, advances `last_fired_ms`, and either skips,
    /// enqueues, or reserves a crash-recoverable immediate firing inside one immediate transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_schedule_slot_fenced(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        queued_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
        candidate_run_id: &str,
    ) -> Result<AdmitScheduleSlotResult, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, String, i64)> = tx
            .prepare_cached(
                "SELECT project_id, spec_json, generation FROM schedules WHERE id = ?1",
            )?
            .query_row([schedule_name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((project_id, spec_json, generation)) = row else {
            return Ok(AdmitScheduleSlotResult::NotFound);
        };
        if let Some(allowed) = allowed_project {
            if project_id != allowed {
                return Ok(AdmitScheduleSlotResult::ForbiddenOwner(project_id));
            }
        }
        if let Some(exp_gen) = expected_generation {
            if generation != exp_gen {
                return Ok(AdmitScheduleSlotResult::StaleGeneration);
            }
        }
        let Some(updated_spec_json) =
            advance_schedule_spec_last_fired(&spec_json, &project_id, fire_at_ms)?
        else {
            return Ok(AdmitScheduleSlotResult::ForbiddenOwner(project_id));
        };
        let existing_firing: Option<i64> = tx
            .prepare_cached(
                "SELECT 1 FROM schedule_firings WHERE schedule_name = ?1 AND fire_at_ms = ?2",
            )?
            .query_row(params![schedule_name, fire_at_ms], |r| r.get(0))
            .optional()?;
        if existing_firing.is_some() {
            return Ok(AdmitScheduleSlotResult::AlreadyClaimed);
        }
        let (workflow, overlap) = extract_schedule_workflow_and_overlap(&updated_spec_json);
        let has_overlap = if overlap == "allow" {
            false
        } else {
            Self::has_overlapping_schedule_run_in_tx(&tx, &project_id, &workflow, None)?
        };
        tx.prepare_cached(
            "UPDATE schedules SET spec_json = ?2 WHERE id = ?1 AND project_id = ?3 AND generation = ?4",
        )?
        .execute(params![schedule_name, &updated_spec_json, &project_id, generation])?;

        if has_overlap && overlap == "skip" {
            tx.prepare_cached(
                "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                 VALUES (?1, ?2, NULL, 'skipped')",
            )?
            .execute(params![schedule_name, fire_at_ms])?;
            tx.commit()?;
            return Ok(AdmitScheduleSlotResult::Skipped {
                project_id,
                spec_json: updated_spec_json,
                generation,
            });
        }
        if has_overlap && overlap == "queue" {
            tx.prepare_cached(
                "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
                 VALUES (?1, ?2, NULL, 'queued')",
            )?
            .execute(params![schedule_name, fire_at_ms])?;
            tx.prepare_cached(
                "INSERT OR IGNORE INTO schedule_queue
                 (schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                schedule_name,
                &project_id,
                generation,
                fire_at_ms,
                queued_at_ms,
            ])?;
            tx.commit()?;
            return Ok(AdmitScheduleSlotResult::Queued {
                project_id,
                spec_json: updated_spec_json,
                generation,
            });
        }

        tx.prepare_cached(
            "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
             VALUES (?1, ?2, ?3, 'starting')",
        )?
        .execute(params![schedule_name, fire_at_ms, candidate_run_id])?;
        tx.prepare_cached(
            "INSERT OR IGNORE INTO schedule_queue
             (schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            schedule_name,
            &project_id,
            generation,
            fire_at_ms,
            queued_at_ms,
        ])?;
        let queue_slot_id: i64 = tx
            .prepare_cached(
                "SELECT id FROM schedule_queue WHERE schedule_name = ?1 AND fire_at_ms = ?2",
            )?
            .query_row(params![schedule_name, fire_at_ms], |r| r.get(0))?;
        tx.commit()?;
        Ok(AdmitScheduleSlotResult::Reserved {
            project_id,
            spec_json: updated_spec_json,
            generation,
            run_id: candidate_run_id.to_string(),
            queue_slot_id,
        })
    }

    /// Updates a claimed firing slot with its resulting `run_id` and `status`, preserving any
    /// previously reserved `run_id` when `run_id` is `None` and never regressing terminal `'started'`.
    pub fn record_schedule_firing_run(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "UPDATE schedule_firings
             SET run_id = COALESCE(?3, run_id),
                 status = CASE WHEN status = 'started' THEN 'started' ELSE ?4 END
             WHERE schedule_name = ?1 AND fire_at_ms = ?2",
        )?
        .execute(params![schedule_name, fire_at_ms, run_id, status])?;
        Ok(())
    }

    /// Atomically updates `schedule_firings` (never regressing terminal `'started'`) and
    /// optionally removes the matching `schedule_queue` slot inside one transaction.
    pub fn complete_schedule_firing_atomic(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
        delete_queue_slot_id: Option<i64>,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached(
            "UPDATE schedule_firings
             SET run_id = COALESCE(?3, run_id),
                 status = CASE WHEN status = 'started' THEN 'started' ELSE ?4 END
             WHERE schedule_name = ?1 AND fire_at_ms = ?2",
        )?
        .execute(params![schedule_name, fire_at_ms, run_id, status])?;
        if let Some(slot_id) = delete_queue_slot_id {
            tx.prepare_cached("DELETE FROM schedule_queue WHERE id = ?1")?
                .execute([slot_id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Durably binds a deterministic `run_id` to a claimed `(schedule_name, fire_at_ms)` firing
    /// before starting the run, returning any previously bound `run_id` for idempotent recovery.
    pub fn reserve_schedule_firing_run(
        &self,
        schedule_name: &str,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<String, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<Option<String>> = tx
            .prepare_cached(
                "SELECT run_id FROM schedule_firings WHERE schedule_name = ?1 AND fire_at_ms = ?2",
            )?
            .query_row(params![schedule_name, fire_at_ms], |r| r.get(0))
            .optional()?;
        if let Some(Some(rid)) = existing {
            if !rid.trim().is_empty() {
                tx.commit()?;
                return Ok(rid);
            }
        }
        tx.prepare_cached(
            "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
             VALUES (?1, ?2, ?3, 'starting')
             ON CONFLICT(schedule_name, fire_at_ms) DO UPDATE SET
               run_id = COALESCE(schedule_firings.run_id, excluded.run_id),
               status = CASE WHEN schedule_firings.status = 'started' THEN 'started' ELSE 'starting' END",
        )?
        .execute(params![schedule_name, fire_at_ms, candidate_run_id])?;
        let final_rid: String = tx
            .prepare_cached(
                "SELECT run_id FROM schedule_firings WHERE schedule_name = ?1 AND fire_at_ms = ?2",
            )?
            .query_row(params![schedule_name, fire_at_ms], |r| r.get(0))?;
        tx.commit()?;
        Ok(final_rid)
    }

    /// Atomically verifies `schedule_queue` slot ownership and generation, checks whether a
    /// previously reserved run already exists in `runs`, and either prunes the completed slot
    /// (`AlreadyStarted`) or reserves one durable `run_id` (`Reserved`) for exactly-once start.
    pub fn reserve_deferred_schedule_firing(
        &self,
        slot_id: i64,
        schedule_name: &str,
        expected_project: &str,
        expected_generation: i64,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<DeferredScheduleReservation, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let slot_row: Option<(String, String, i64, i64)> = tx
            .prepare_cached(
                "SELECT schedule_name, project_id, schedule_generation, fire_at_ms
                 FROM schedule_queue WHERE id = ?1",
            )?
            .query_row([slot_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let Some((s_name, s_proj, s_gen, s_fire)) = slot_row else {
            return Ok(DeferredScheduleReservation::Stale);
        };
        if s_name != schedule_name
            || s_proj != expected_project
            || s_gen != expected_generation
            || s_fire != fire_at_ms
        {
            return Ok(DeferredScheduleReservation::Stale);
        }
        let sched_spec: Option<String> = tx
            .prepare_cached(
                "SELECT spec_json FROM schedules WHERE id = ?1 AND project_id = ?2 AND generation = ?3",
            )?
            .query_row(
                params![schedule_name, expected_project, expected_generation],
                |r| r.get(0),
            )
            .optional()?;
        let Some(spec_json) = sched_spec else {
            tx.prepare_cached("DELETE FROM schedule_queue WHERE id = ?1")?
                .execute([slot_id])?;
            tx.prepare_cached(
                "UPDATE schedule_firings SET status = 'failed'
                 WHERE schedule_name = ?1 AND fire_at_ms = ?2 AND status = 'starting'",
            )?
            .execute(params![schedule_name, fire_at_ms])?;
            tx.commit()?;
            return Ok(DeferredScheduleReservation::Stale);
        };
        let firing: Option<(Option<String>, String)> = tx
            .prepare_cached(
                "SELECT run_id, status FROM schedule_firings
                 WHERE schedule_name = ?1 AND fire_at_ms = ?2",
            )?
            .query_row(params![schedule_name, fire_at_ms], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((Some(existing_rid), status)) = firing.clone() {
            if !existing_rid.trim().is_empty() {
                let run_exists: Option<i64> = tx
                    .prepare_cached("SELECT 1 FROM runs WHERE run_id = ?1")?
                    .query_row([existing_rid.as_str()], |r| r.get(0))
                    .optional()?;
                if status == "started" || run_exists.is_some() {
                    tx.prepare_cached(
                        "UPDATE schedule_firings SET status = 'started'
                         WHERE schedule_name = ?1 AND fire_at_ms = ?2",
                    )?
                    .execute(params![schedule_name, fire_at_ms])?;
                    tx.prepare_cached("DELETE FROM schedule_queue WHERE id = ?1")?
                        .execute([slot_id])?;
                    tx.commit()?;
                    return Ok(DeferredScheduleReservation::AlreadyStarted(existing_rid));
                }
            }
        }
        let (workflow, overlap) = extract_schedule_workflow_and_overlap(&spec_json);
        if overlap != "allow"
            && Self::has_overlapping_schedule_run_in_tx(
                &tx,
                expected_project,
                &workflow,
                Some((schedule_name, fire_at_ms)),
            )?
        {
            return Ok(DeferredScheduleReservation::Busy);
        }
        if let Some((Some(existing_rid), _)) = firing {
            if !existing_rid.trim().is_empty() {
                tx.prepare_cached(
                    "UPDATE schedule_firings SET status = 'starting'
                     WHERE schedule_name = ?1 AND fire_at_ms = ?2",
                )?
                .execute(params![schedule_name, fire_at_ms])?;
                tx.commit()?;
                return Ok(DeferredScheduleReservation::Reserved(existing_rid));
            }
        }
        tx.prepare_cached(
            "INSERT INTO schedule_firings (schedule_name, fire_at_ms, run_id, status)
             VALUES (?1, ?2, ?3, 'starting')
             ON CONFLICT(schedule_name, fire_at_ms) DO UPDATE SET
               run_id = COALESCE(schedule_firings.run_id, excluded.run_id),
               status = 'starting'",
        )?
        .execute(params![schedule_name, fire_at_ms, candidate_run_id])?;
        let reserved_rid: String = tx
            .prepare_cached(
                "SELECT run_id FROM schedule_firings WHERE schedule_name = ?1 AND fire_at_ms = ?2",
            )?
            .query_row(params![schedule_name, fire_at_ms], |r| r.get(0))?;
        tx.commit()?;
        Ok(DeferredScheduleReservation::Reserved(reserved_rid))
    }

    /// Enqueues a deferred `overlap: queue` firing slot in `schedule_queue`, verifying inside
    /// the write transaction that the schedule still belongs to `(project_id, schedule_generation)`.
    pub fn enqueue_schedule_slot(
        &self,
        schedule_name: &str,
        project_id: &str,
        schedule_generation: i64,
        fire_at_ms: i64,
        queued_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let matches: Option<i64> = tx
            .prepare_cached(
                "SELECT 1 FROM schedules WHERE id = ?1 AND project_id = ?2 AND generation = ?3",
            )?
            .query_row(
                params![schedule_name, project_id, schedule_generation],
                |r| r.get(0),
            )
            .optional()?;
        if matches.is_none() {
            return Ok(false);
        }
        let changed = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO schedule_queue
                 (schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                schedule_name,
                project_id,
                schedule_generation,
                fire_at_ms,
                queued_at_ms
            ])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Lists pending queued schedule slots ordered FIFO by `id ASC`.
    pub fn list_queued_schedule_slots(&self) -> Result<Vec<QueuedScheduleSlot>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, schedule_name, project_id, schedule_generation, fire_at_ms, queued_at_ms
             FROM schedule_queue ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(QueuedScheduleSlot {
                id: r.get(0)?,
                schedule_name: r.get(1)?,
                project_id: r.get(2)?,
                schedule_generation: r.get(3)?,
                fire_at_ms: r.get(4)?,
                queued_at_ms: r.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Removes one processed queued schedule slot by row id.
    pub fn delete_queued_schedule_slot(&self, id: i64) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached("DELETE FROM schedule_queue WHERE id = ?1")?
            .execute([id])?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Webhooks, public events, and persistent outbox deliveries
    // -------------------------------------------------------------------------

    /// Lists all configured webhooks ordered by `name ASC`.
    pub fn list_webhooks(&self) -> Result<Vec<PersistedWebhookRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT name, url, secret, failed_deliveries FROM webhooks ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], map_webhook_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Fetches one configured webhook by name.
    pub fn get_webhook(&self, name: &str) -> Result<Option<PersistedWebhookRow>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached(
                "SELECT name, url, secret, failed_deliveries FROM webhooks WHERE name = ?1",
            )?
            .query_row([name], map_webhook_row)
            .optional()?;
        Ok(row)
    }

    /// Inserts or replaces a webhook endpoint in `webhooks`.
    pub fn upsert_webhook(&self, name: &str, url: &str, secret: &str) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO webhooks (name, url, secret, failed_deliveries)
             VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(name) DO UPDATE SET
               url = excluded.url,
               secret = excluded.secret",
        )?
        .execute(params![name, url, secret])?;
        Ok(())
    }

    /// Removes a webhook endpoint and cancels its pending deliveries; returns `false` if absent.
    pub fn remove_webhook(&self, name: &str) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached("DELETE FROM outbox WHERE webhook_name = ?1 AND status = 'pending'")?
            .execute([name])?;
        let changed = tx
            .prepare_cached("DELETE FROM webhooks WHERE name = ?1")?
            .execute([name])?;
        let total = total_failed_webhook_deliveries_on_conn(&tx)?;
        tx.commit()?;
        self.failed_webhook_deliveries
            .store(total, std::sync::atomic::Ordering::Release);
        Ok(changed > 0)
    }

    /// Increments `failed_deliveries` on `webhook_name` when retries are exhausted.
    pub fn increment_webhook_failed_deliveries(
        &self,
        webhook_name: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached(
            "UPDATE webhooks SET failed_deliveries = failed_deliveries + 1 WHERE name = ?1",
        )?
        .execute([webhook_name])?;
        let total = total_failed_webhook_deliveries_on_conn(&tx)?;
        tx.commit()?;
        self.failed_webhook_deliveries
            .store(total, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Returns total dead-lettered webhook deliveries across all webhooks.
    pub fn total_failed_webhook_deliveries(&self) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        total_failed_webhook_deliveries_on_conn(&conn)
    }

    /// Atomically appends a row into `public_events` and enqueues one `pending`
    /// webhook delivery in `outbox` for every registered webhook.
    pub fn append_public_event_and_enqueue_webhooks(
        &self,
        at_ms: i64,
        kind: &str,
        run_id: &str,
        payload_json: &str,
    ) -> Result<u64, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pos = append_public_event_in_tx(&tx, at_ms, kind, run_id, payload_json)?;
        tx.commit()?;
        Ok(pos)
    }

    /// Reads raw rows from `public_events` strictly after `since_position`.
    pub fn list_public_event_records_since(
        &self,
        since_position: u64,
        limit: usize,
    ) -> Result<Vec<PersistedPublicEventRow>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT position, at_ms, kind, run_id, body_json
             FROM public_events WHERE position > ?1 ORDER BY position ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                i64::try_from(since_position).unwrap_or(i64::MAX),
                i64::try_from(limit).unwrap_or(100),
            ],
            |r| {
                Ok(PersistedPublicEventRow {
                    position: u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                    at_ms: r.get(1)?,
                    kind: r.get(2)?,
                    run_id: r.get(3)?,
                    body_json: r.get(4)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Lists due `pending` webhook deliveries ready to send at `now_ms`.
    pub fn due_webhook_deliveries(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PersistedOutboxDelivery>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, webhook_name, event_position, topic, payload, created_at_ms, attempts, next_attempt_at_ms, status, last_error
             FROM outbox
             WHERE status = 'pending' AND webhook_name != '' AND next_attempt_at_ms <= ?1
             ORDER BY id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![now_ms, i64::try_from(limit).unwrap_or(50)],
            map_outbox_delivery_row,
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Schedules a failed webhook delivery for retry after backoff.
    pub fn reschedule_webhook_delivery(
        &self,
        id: i64,
        attempts: u32,
        next_attempt_at_ms: i64,
        last_error: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "UPDATE outbox
             SET attempts = ?2, next_attempt_at_ms = ?3, last_error = ?4
             WHERE id = ?1",
        )?
        .execute(params![
            id,
            i64::from(attempts),
            next_attempt_at_ms,
            last_error
        ])?;
        Ok(())
    }

    /// Marks an exhausted webhook delivery as `dead_letter` and increments `webhooks.failed_deliveries`.
    pub fn mark_webhook_delivery_dead_letter(
        &self,
        id: i64,
        webhook_name: &str,
        attempts: u32,
        last_error: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached(
            "UPDATE outbox
             SET status = 'dead_letter', attempts = ?2, last_error = ?3
             WHERE id = ?1",
        )?
        .execute(params![id, i64::from(attempts), last_error])?;
        tx.prepare_cached(
            "UPDATE webhooks SET failed_deliveries = failed_deliveries + 1 WHERE name = ?1",
        )?
        .execute([webhook_name])?;
        let total = total_failed_webhook_deliveries_on_conn(&tx)?;
        tx.commit()?;
        self.failed_webhook_deliveries
            .store(total, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Run starters (`no_self_approval` across restarts)
    // -------------------------------------------------------------------------

    /// Persists the actor and spend-accounting project key that started `run_id` in `run_starters`.
    pub fn record_run_starter(
        &self,
        run_id: &str,
        actor_id: &str,
        project_id: &str,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        record_run_starter_in_conn(&conn, run_id, actor_id, project_id, created_at_ms)
    }

    /// Looks up the persisted starter actor id for `run_id`.
    pub fn get_run_starter(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let actor = conn
            .prepare_cached("SELECT actor_id FROM run_starters WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?;
        Ok(actor)
    }

    /// Looks up the persisted spend-accounting project key for `run_id`.
    pub fn get_run_project(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let project = conn
            .prepare_cached("SELECT project_id FROM run_starters WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?;
        Ok(project)
    }

    /// Looks up the current persisted lifecycle status string for `run_id` in `runs` (`O(1)` PK lookup).
    pub fn get_run_status(&self, run_id: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let status = conn
            .prepare_cached("SELECT status FROM runs WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?;
        Ok(status)
    }

    // -------------------------------------------------------------------------
    // Organization policy state & UTC daily/monthly spend buckets
    // -------------------------------------------------------------------------

    /// Persists the active signed organization policy bundle JSON.
    pub fn save_policy_bundle_json(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO policy_state (id, bundle_json, updated_at_ms)
             VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET
               bundle_json = excluded.bundle_json,
               updated_at_ms = excluded.updated_at_ms",
        )?
        .execute(params![bundle_json, updated_at_ms])?;
        Ok(())
    }

    /// Atomically persists a signed policy bundle only when no bundle exists yet or the existing
    /// persisted `updated_at_ms` is strictly older than `updated_at_ms`. Returns `true` when
    /// persisted and `false` when superseded by an equal or newer bundle.
    pub fn save_policy_bundle_monotonic(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "INSERT INTO policy_state (id, bundle_json, updated_at_ms)
                 VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                   bundle_json = excluded.bundle_json,
                   updated_at_ms = excluded.updated_at_ms
                 WHERE policy_state.updated_at_ms < excluded.updated_at_ms",
            )?
            .execute(params![bundle_json, updated_at_ms])?;
        Ok(changed > 0)
    }

    /// Monotonic save entry point matching PostgreSQL's transactional notify signature.
    pub fn save_policy_bundle_monotonic_with_notify(
        &self,
        bundle_json: &str,
        updated_at_ms: i64,
        _notify: Option<(&str, &str)>,
    ) -> Result<bool, StoreError> {
        self.save_policy_bundle_monotonic(bundle_json, updated_at_ms)
    }

    /// Loads the persisted signed organization policy bundle JSON, if any.
    pub fn load_policy_bundle_json(&self) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let json = conn
            .prepare_cached("SELECT bundle_json FROM policy_state WHERE id = 1")?
            .query_row([], |r| r.get(0))
            .optional()?;
        Ok(json)
    }

    /// Removes the persisted signed organization policy bundle row from `policy_state`.
    pub fn clear_policy_bundle_json(&self) -> Result<(), StoreError> {
        let conn = self.lock()?;
        clear_policy_bundle_on_conn(&conn)
    }

    /// Adds `used` to a UTC day and month of `project_id`, and answers what both add up to.
    pub fn record_spend(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
        used: &Used,
    ) -> Result<(Used, Used), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let [cost_micros, tokens, unpriced_tokens] = used_to_columns(used);
        let add = |period: LimitPeriod, key: &str| -> Result<Used, StoreError> {
            Ok(tx
                .prepare_cached(
                    "INSERT INTO spend_totals
                       (project_id, bucket_kind, bucket_key, cost_micros, tokens, unpriced_tokens)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(project_id, bucket_kind, bucket_key) DO UPDATE SET
                       cost_micros = spend_totals.cost_micros + excluded.cost_micros,
                       tokens = spend_totals.tokens + excluded.tokens,
                       unpriced_tokens = spend_totals.unpriced_tokens + excluded.unpriced_tokens
                     RETURNING cost_micros, tokens, unpriced_tokens",
                )?
                .query_row(
                    params![
                        project_id,
                        period.noun(),
                        key,
                        cost_micros,
                        tokens,
                        unpriced_tokens
                    ],
                    used_in_row,
                )?)
        };
        let totals = (
            add(LimitPeriod::Day, day_key)?,
            add(LimitPeriod::Month, month_key)?,
        );
        tx.commit()?;
        Ok(totals)
    }

    /// What a UTC day and month of `project_id` add up to.
    pub fn get_spend(
        &self,
        project_id: &str,
        day_key: &str,
        month_key: &str,
    ) -> Result<(Used, Used), StoreError> {
        let conn = self.lock()?;
        let read = |period: LimitPeriod, key: &str| -> Result<Used, StoreError> {
            Ok(conn
                .prepare_cached(
                    "SELECT cost_micros, tokens, unpriced_tokens FROM spend_totals
                     WHERE project_id = ?1 AND bucket_kind = ?2 AND bucket_key = ?3",
                )?
                .query_row(params![project_id, period.noun(), key], used_in_row)
                .optional()?
                .unwrap_or_default())
        };
        Ok((
            read(LimitPeriod::Day, day_key)?,
            read(LimitPeriod::Month, month_key)?,
        ))
    }

    /// What each project that used something in the `period` of `key` used, by its name.
    pub fn spend_by_project(
        &self,
        period: LimitPeriod,
        key: &str,
    ) -> Result<Vec<(String, Used)>, StoreError> {
        let conn = self.lock()?;
        let mut read = conn.prepare_cached(
            "SELECT cost_micros, tokens, unpriced_tokens, project_id FROM spend_totals
             WHERE bucket_kind = ?1 AND bucket_key = ?2 ORDER BY project_id",
        )?;
        let rows = read.query_map(params![period.noun(), key], |row| {
            Ok((row.get(3)?, used_in_row(row)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// Removes the persisted signed organization policy bundle row from `policy_state` on `conn`.
pub fn clear_policy_bundle_on_conn(conn: &Connection) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM policy_state WHERE id = 1")?
        .execute([])?;
    Ok(())
}

/// Persists the actor and spend-accounting project key into `run_starters` on an open connection
/// or transaction.
pub(crate) fn record_run_starter_in_conn(
    conn: &Connection,
    run_id: &str,
    actor_id: &str,
    project_id: &str,
    created_at_ms: i64,
) -> Result<(), StoreError> {
    let project = if project_id.trim().is_empty() {
        "default"
    } else {
        project_id.trim()
    };
    conn.prepare_cached(
        "INSERT OR IGNORE INTO run_starters (run_id, actor_id, project_id, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![run_id, actor_id, project, created_at_ms])?;
    Ok(())
}

impl SqliteStore {
    // -------------------------------------------------------------------------
    // Opened decision places, hashed web sessions, multi-pod counters, draft PRs, reconcile locks
    // -------------------------------------------------------------------------

    /// Records that `actor_key` inspected `place` on `(run_id, decision_id)` durably in `opened_places`.
    pub fn record_opened_place(
        &self,
        actor_key: &str,
        decision_id: &str,
        run_id: &str,
        place: &str,
        opened_at_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO opened_places (actor_key, decision_id, run_id, place, opened_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(actor_key, decision_id, place) DO UPDATE SET
               opened_at_ms = MAX(opened_places.opened_at_ms, excluded.opened_at_ms)",
        )?
        .execute(params![actor_key, decision_id, run_id, place, opened_at_ms])?;
        Ok(())
    }

    /// Lists all recorded opened review places for `(actor_key, decision_id)` sorted lexicographically.
    pub fn opened_places_for_actor(
        &self,
        actor_key: &str,
        decision_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT place FROM opened_places
             WHERE actor_key = ?1 AND decision_id = ?2
             ORDER BY place ASC",
        )?;
        let rows = stmt.query_map(params![actor_key, decision_id], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Persists hashed browser sessions atomically, including the maintenance handoff.
    pub fn upsert_web_sessions(&self, rows: &[PersistedWebSessionRow]) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut stmt = tx.prepare_cached(
            "INSERT INTO web_sessions
             (session_hash, auth_json, created_at_ms, last_active_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_hash) DO UPDATE SET
               auth_json = excluded.auth_json,
               last_active_ms = MAX(web_sessions.last_active_ms, excluded.last_active_ms),
               expires_at_ms = excluded.expires_at_ms",
        )?;
        for row in rows {
            stmt.execute(params![
                row.session_hash,
                row.auth_json,
                row.created_at_ms,
                row.last_active_ms,
                row.expires_at_ms,
            ])?;
        }
        drop(stmt);
        tx.commit()?;
        Ok(())
    }

    /// Loads one persisted hashed web session by `session_hash`.
    pub fn get_web_session(
        &self,
        session_hash: &str,
    ) -> Result<Option<PersistedWebSessionRow>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached(
                "SELECT session_hash, auth_json, created_at_ms, last_active_ms, expires_at_ms
                 FROM web_sessions WHERE session_hash = ?1",
            )?
            .query_row([session_hash], |r| {
                Ok(PersistedWebSessionRow {
                    session_hash: r.get(0)?,
                    auth_json: r.get(1)?,
                    created_at_ms: r.get(2)?,
                    last_active_ms: r.get(3)?,
                    expires_at_ms: r.get(4)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Atomically extends `last_active_ms` and sliding `expires_at_ms` for an unexpired web session.
    /// Returns `true` when the row exists and is still valid, `false` when deleted/revoked or expired.
    pub fn touch_web_session(
        &self,
        session_hash: &str,
        last_active_ms: i64,
        new_expires_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "UPDATE web_sessions
                 SET last_active_ms = MAX(last_active_ms, ?2),
                     expires_at_ms = MAX(expires_at_ms, ?3)
                 WHERE session_hash = ?1 AND expires_at_ms > ?2",
            )?
            .execute(params![session_hash, last_active_ms, new_expires_at_ms])?;
        Ok(changed > 0)
    }

    /// Deletes a persisted web session by `session_hash`.
    pub fn delete_web_session(&self, session_hash: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached("DELETE FROM web_sessions WHERE session_hash = ?1")?
            .execute([session_hash])?;
        Ok(changed > 0)
    }

    /// Deletes a persisted web session only if its durable `expires_at_ms <= now_ms`.
    pub fn delete_web_session_if_expired(
        &self,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "DELETE FROM web_sessions WHERE session_hash = ?1 AND expires_at_ms <= ?2",
            )?
            .execute(params![session_hash, now_ms])?;
        Ok(changed > 0)
    }

    /// Inserts a short-lived pending OIDC PKCE login state and prunes expired entries.
    pub fn insert_oidc_pending_login(
        &self,
        row: &PersistedOidcPendingLogin,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached("DELETE FROM oidc_pending_logins WHERE expires_at_ms <= ?1")?
            .execute([now_ms])?;
        tx.prepare_cached(
            "INSERT INTO oidc_pending_logins
             (state_hash, code_verifier, redirect_uri, next_path, created_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(state_hash) DO UPDATE SET
               code_verifier = excluded.code_verifier,
               redirect_uri = excluded.redirect_uri,
               next_path = excluded.next_path,
               created_at_ms = excluded.created_at_ms,
               expires_at_ms = excluded.expires_at_ms",
        )?
        .execute(params![
            row.state_hash,
            row.code_verifier,
            row.redirect_uri,
            row.next_path,
            row.created_at_ms,
            row.expires_at_ms,
        ])?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically consumes and returns a pending OIDC PKCE login state if present and unexpired.
    pub fn take_oidc_pending_login(
        &self,
        state_hash: &str,
        now_ms: i64,
    ) -> Result<Option<PersistedOidcPendingLogin>, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = tx
            .prepare_cached(
                "SELECT state_hash, code_verifier, redirect_uri, next_path, created_at_ms, expires_at_ms
                 FROM oidc_pending_logins WHERE state_hash = ?1",
            )?
            .query_row([state_hash], |r| {
                Ok(PersistedOidcPendingLogin {
                    state_hash: r.get(0)?,
                    code_verifier: r.get(1)?,
                    redirect_uri: r.get(2)?,
                    next_path: r.get(3)?,
                    created_at_ms: r.get(4)?,
                    expires_at_ms: r.get(5)?,
                })
            })
            .optional()?;
        if row.is_some() {
            tx.prepare_cached("DELETE FROM oidc_pending_logins WHERE state_hash = ?1")?
                .execute([state_hash])?;
        }
        tx.commit()?;
        Ok(row.filter(|r| r.expires_at_ms > now_ms))
    }

    /// Deletes expired or idle web sessions from `web_sessions`.
    pub fn prune_expired_web_sessions(
        &self,
        now_ms: i64,
        idle_cutoff_ms: i64,
    ) -> Result<usize, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "DELETE FROM web_sessions WHERE expires_at_ms <= ?1 OR last_active_ms <= ?2",
            )?
            .execute(params![now_ms, idle_cutoff_ms])?;
        Ok(changed)
    }

    /// Atomically checks and adds `delta_tokens` to `gateway_run_usage` for `run_id`.
    /// A capped addition reserves capacity until settlement. An uncapped addition records spend.
    /// Returns `(total_tokens, allowed)` where `allowed == false` when the addition
    /// would exceed `limit_tokens` (and the stored total is left unchanged).
    pub fn add_gateway_run_usage(
        &self,
        run_id: &str,
        delta_tokens: u64,
        now_ms: i64,
        limit_tokens: Option<u64>,
    ) -> Result<(u64, bool), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_i: i64 = tx
            .prepare_cached("SELECT tokens FROM gateway_run_usage WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        let current = u64::try_from(current_i).unwrap_or(0);
        let next = current.saturating_add(delta_tokens);
        if let Some(cap) = limit_tokens {
            if cap > 0 && next > cap {
                return Ok((current, false));
            }
        }
        let next_i = i64::try_from(next).unwrap_or(i64::MAX);
        let reserved = if limit_tokens.is_some_and(|cap| cap > 0) {
            i64::try_from(delta_tokens).unwrap_or(i64::MAX)
        } else {
            0
        };
        tx.prepare_cached(
            "INSERT INTO gateway_run_usage (run_id, tokens, updated_at_ms, reserved_tokens)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET
               tokens = excluded.tokens,
               reserved_tokens = gateway_run_usage.reserved_tokens + excluded.reserved_tokens,
               updated_at_ms = excluded.updated_at_ms",
        )?
        .execute(params![run_id, next_i, now_ms, reserved])?;
        tx.commit()?;
        Ok((next, true))
    }

    /// Atomically settles a prior gateway token reservation (`reserved_tokens`) against
    /// actual `observed_tokens`, clamping the resulting usage at zero.
    pub fn settle_gateway_run_usage(
        &self,
        run_id: &str,
        reserved_tokens: u64,
        observed_tokens: u64,
        now_ms: i64,
    ) -> Result<u64, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_i: i64 = tx
            .prepare_cached("SELECT tokens FROM gateway_run_usage WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        let current = u64::try_from(current_i).unwrap_or(0);
        let next = current
            .saturating_sub(reserved_tokens)
            .saturating_add(observed_tokens);
        let next_i = i64::try_from(next).unwrap_or(i64::MAX);
        let released = i64::try_from(reserved_tokens).unwrap_or(i64::MAX);
        tx.prepare_cached(
            "INSERT INTO gateway_run_usage (run_id, tokens, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(run_id) DO UPDATE SET
               tokens = excluded.tokens,
               reserved_tokens = MAX(0, gateway_run_usage.reserved_tokens - ?4),
               updated_at_ms = excluded.updated_at_ms",
        )?
        .execute(params![run_id, next_i, now_ms, released])?;
        tx.commit()?;
        Ok(next)
    }

    /// Reads the accumulated gateway token count for `run_id`.
    pub fn get_gateway_run_usage(&self, run_id: &str) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let current_i: i64 = conn
            .prepare_cached("SELECT tokens FROM gateway_run_usage WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        Ok(u64::try_from(current_i).unwrap_or(0))
    }

    /// Idempotently raises the durable gateway token floor for `run_id` to at least `floor_tokens`.
    pub fn seed_gateway_run_usage_floor(
        &self,
        run_id: &str,
        floor_tokens: u64,
        now_ms: i64,
    ) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let floor_i = i64::try_from(floor_tokens).unwrap_or(i64::MAX);
        conn.prepare_cached(
            "INSERT INTO gateway_run_usage (run_id, tokens, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(run_id) DO UPDATE SET
               tokens = MAX(gateway_run_usage.tokens,
                 MIN(9223372036854775807, excluded.tokens + gateway_run_usage.reserved_tokens)),
               updated_at_ms = MAX(gateway_run_usage.updated_at_ms, excluded.updated_at_ms)",
        )?
        .execute(params![run_id, floor_i, now_ms])?;
        let current_i: i64 = conn
            .prepare_cached("SELECT tokens FROM gateway_run_usage WHERE run_id = ?1")?
            .query_row([run_id], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        Ok(u64::try_from(current_i).unwrap_or(0))
    }

    /// Atomically checks and increments the per-minute rate limit window for `actor_key`.
    /// Returns `true` when the request is allowed, or `false` when `limit_per_minute` is reached.
    pub fn check_and_increment_rate_limit(
        &self,
        actor_key: &str,
        window_minute: i64,
        limit_per_minute: u32,
    ) -> Result<bool, StoreError> {
        /// Retention horizon in minutes kept in `rate_limit_windows` before pruning stale windows.
        const RATE_WINDOW_RETAIN_MINUTES: i64 = 5;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_i: i64 = tx
            .prepare_cached(
                "SELECT request_count FROM rate_limit_windows
                 WHERE actor_key = ?1 AND window_minute = ?2",
            )?
            .query_row(params![actor_key, window_minute], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        if current_i >= i64::from(limit_per_minute) {
            return Ok(false);
        }
        tx.prepare_cached(
            "INSERT INTO rate_limit_windows (actor_key, window_minute, request_count)
             VALUES (?1, ?2, 1)
             ON CONFLICT(actor_key, window_minute) DO UPDATE SET
               request_count = rate_limit_windows.request_count + 1",
        )?
        .execute(params![actor_key, window_minute])?;
        let prune_before = window_minute.saturating_sub(RATE_WINDOW_RETAIN_MINUTES);
        tx.prepare_cached("DELETE FROM rate_limit_windows WHERE window_minute < ?1")?
            .execute([prune_before])?;
        tx.commit()?;
        Ok(true)
    }

    /// Loads the persisted draft PR record for `(project_id, workflow_name)`, if any.
    pub fn get_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<Option<PersistedWorkflowDraftPr>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached(
                "SELECT project_id, workflow_name, branch_name, pr_number, revision, head_sha, pending_head_sha, updated_at_ms
                 FROM workflow_draft_prs WHERE project_id = ?1 AND workflow_name = ?2",
            )?
            .query_row(params![project_id, workflow_name], |r| {
                Ok(PersistedWorkflowDraftPr {
                    project_id: r.get(0)?,
                    workflow_name: r.get(1)?,
                    branch_name: r.get(2)?,
                    pr_number: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
                    revision: r.get(4)?,
                    head_sha: r.get(5)?,
                    pending_head_sha: r.get(6)?,
                    updated_at_ms: r.get(7)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Upserts a persisted workflow draft PR record in `workflow_draft_prs`.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
        branch_name: &str,
        pr_number: u64,
        revision: &str,
        head_sha: &str,
        updated_at_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "INSERT INTO workflow_draft_prs
             (project_id, workflow_name, branch_name, pr_number, revision, head_sha, pending_head_sha, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7)
             ON CONFLICT(project_id, workflow_name) DO UPDATE SET
               branch_name = excluded.branch_name,
               pr_number = excluded.pr_number,
               revision = excluded.revision,
               head_sha = excluded.head_sha,
               pending_head_sha = '',
               updated_at_ms = excluded.updated_at_ms",
        )?
        .execute(params![
            project_id,
            workflow_name,
            branch_name,
            i64::try_from(pr_number).unwrap_or(i64::MAX),
            revision,
            head_sha,
            updated_at_ms,
        ])?;
        Ok(())
    }

    /// Atomically inserts (when `expected_revision` is `None`) or updates (when `expected_revision`
    /// matches the current stored `revision`) a persisted workflow draft PR record.
    pub fn cas_upsert_workflow_draft_pr(
        &self,
        draft: &PersistedWorkflowDraftPr,
        expected_revision: Option<&str>,
    ) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing_rev: Option<String> = tx
            .prepare_cached(
                "SELECT revision FROM workflow_draft_prs WHERE project_id = ?1 AND workflow_name = ?2",
            )?
            .query_row(params![&draft.project_id, &draft.workflow_name], |r| r.get(0))
            .optional()?;
        let pr_i = i64::try_from(draft.pr_number).unwrap_or(i64::MAX);
        match (expected_revision, existing_rev.as_deref()) {
            (None, None) => {
                tx.prepare_cached(
                    "INSERT INTO workflow_draft_prs
                     (project_id, workflow_name, branch_name, pr_number, revision, head_sha, pending_head_sha, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .execute(params![
                    &draft.project_id,
                    &draft.workflow_name,
                    &draft.branch_name,
                    pr_i,
                    &draft.revision,
                    &draft.head_sha,
                    &draft.pending_head_sha,
                    draft.updated_at_ms,
                ])?;
            }
            (Some(exp), Some(cur)) if exp == cur => {
                tx.prepare_cached(
                    "UPDATE workflow_draft_prs
                     SET branch_name = ?3, pr_number = ?4, revision = ?5, head_sha = ?6, pending_head_sha = ?7, updated_at_ms = ?8
                     WHERE project_id = ?1 AND workflow_name = ?2 AND revision = ?9",
                )?
                .execute(params![
                    &draft.project_id,
                    &draft.workflow_name,
                    &draft.branch_name,
                    pr_i,
                    &draft.revision,
                    &draft.head_sha,
                    &draft.pending_head_sha,
                    draft.updated_at_ms,
                    exp,
                ])?;
            }
            _ => return Ok(false),
        }
        tx.commit()?;
        Ok(true)
    }

    /// Deletes a persisted workflow draft PR record from `workflow_draft_prs`.
    pub fn delete_workflow_draft_pr(
        &self,
        project_id: &str,
        workflow_name: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "DELETE FROM workflow_draft_prs WHERE project_id = ?1 AND workflow_name = ?2",
            )?
            .execute(params![project_id, workflow_name])?;
        Ok(changed > 0)
    }

    /// Deletes a persisted workflow draft PR record only if its stored `revision` matches
    /// `expected_revision`, preventing retirement of a concurrently replaced draft PR.
    pub fn delete_workflow_draft_pr_if_revision(
        &self,
        project_id: &str,
        workflow_name: &str,
        expected_revision: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn
            .prepare_cached(
                "DELETE FROM workflow_draft_prs
                 WHERE project_id = ?1 AND workflow_name = ?2 AND revision = ?3",
            )?
            .execute(params![project_id, workflow_name, expected_revision])?;
        Ok(changed > 0)
    }

    /// Atomically acquires a time-bounded merge-queue reconciliation lock for `project_id`.
    /// Returns `true` when acquired (or renewed by the same `holder_id`), `false` when held by another active holder.
    pub fn try_acquire_merge_queue_reconcile_lock(
        &self,
        project_id: &str,
        holder_id: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<bool, StoreError> {
        let expires_at_ms = now_ms.saturating_add(ttl_ms.max(1));
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, i64)> = tx
            .prepare_cached(
                "SELECT holder_id, expires_at_ms FROM merge_queue_reconcile_locks
                 WHERE project_id = ?1",
            )?
            .query_row([project_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((cur_holder, cur_exp)) = existing {
            if cur_holder != holder_id && cur_exp > now_ms {
                return Ok(false);
            }
        }
        tx.prepare_cached(
            "INSERT INTO merge_queue_reconcile_locks (project_id, holder_id, expires_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(project_id) DO UPDATE SET
               holder_id = excluded.holder_id,
               expires_at_ms = excluded.expires_at_ms",
        )?
        .execute(params![project_id, holder_id, expires_at_ms])?;
        tx.commit()?;
        Ok(true)
    }

    /// Releases the merge-queue reconciliation lock for `project_id` if still owned by `holder_id`.
    pub fn release_merge_queue_reconcile_lock(
        &self,
        project_id: &str,
        holder_id: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.prepare_cached(
            "DELETE FROM merge_queue_reconcile_locks WHERE project_id = ?1 AND holder_id = ?2",
        )?
        .execute(params![project_id, holder_id])?;
        Ok(())
    }

    /// Returns whether `holder_id` currently owns an unexpired reconciliation lock for `project_id`.
    pub fn is_merge_queue_reconcile_lock_held(
        &self,
        project_id: &str,
        holder_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let held = conn
            .prepare_cached(
                "SELECT 1 FROM merge_queue_reconcile_locks
                 WHERE project_id = ?1 AND holder_id = ?2 AND expires_at_ms > ?3",
            )?
            .query_row(params![project_id, holder_id, now_ms], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        Ok(held)
    }
}

/// Inserts a row into `public_events` inside an open write transaction and enqueues
/// one pending `outbox` delivery for every registered webhook.
pub(crate) fn append_public_event_in_tx(
    tx: &Connection,
    at_ms: i64,
    kind: &str,
    run_id: &str,
    body_json: &str,
) -> Result<u64, StoreError> {
    tx.prepare_cached(
        "INSERT INTO public_events (at_ms, kind, run_id, body_json)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![at_ms, kind, run_id, body_json])?;
    let pos_i = tx.last_insert_rowid();
    let pos = u64::try_from(pos_i).unwrap_or(0);

    let webhook_names: Vec<String> = {
        let mut stmt = tx.prepare_cached("SELECT name FROM webhooks ORDER BY name ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if !webhook_names.is_empty() {
        let mut payload_val: serde_json::Value =
            serde_json::from_str(body_json).unwrap_or_else(|_| serde_json::json!({}));
        mirror_decision_id_field(&mut payload_val);
        let record_json = serde_json::to_string(&serde_json::json!({
            "position": pos,
            "at_ms": at_ms,
            "kind": kind,
            "run_id": run_id,
            "payload": payload_val,
        }))?;
        let mut ins = tx.prepare_cached(
            "INSERT INTO outbox
             (topic, payload, created_at_ms, attempts, webhook_name, event_position, next_attempt_at_ms, status)
             VALUES (?1, ?2, ?3, 0, ?4, ?5, ?3, 'pending')",
        )?;
        for name in webhook_names {
            ins.execute(params![kind, record_json, at_ms, name, pos_i])?;
        }
    }
    Ok(pos)
}

/// Mirrors `"decision"` into `"decision_id"` when serialized from `PublicEvent` so
/// bridges and webhook consumers reading either field name work consistently.
pub fn mirror_decision_id_field(val: &mut serde_json::Value) {
    if let Some(obj) = val.as_object_mut() {
        if !obj.contains_key("decision_id") {
            if let Some(dec) = obj.get("decision").cloned() {
                obj.insert("decision_id".to_string(), dec);
            }
        }
    }
}

/// The state of `run` with every event `conn` sees, those of its open transaction included.
pub(crate) fn run_state(conn: &Connection, run: &RunId) -> Result<RunState, StoreError> {
    let state = run_snapshot(conn, run)?.unwrap_or_default();
    let events = events_after(conn, run, state.last_seq)?;
    Ok(events.iter().fold(state, fold))
}

fn run_snapshot(conn: &Connection, run_id: &RunId) -> Result<Option<RunState>, StoreError> {
    let row: Option<(String, i64)> = conn
        .prepare_cached("SELECT state_json, snapshot_version FROM run_snapshots WHERE run_id = ?1")?
        .query_row([run_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((json, snap_ver)) = row else {
        return Ok(None);
    };
    if snap_ver != i64::from(PROJECTION_VERSION) {
        return Ok(None);
    }
    match serde_json::from_str::<RunState>(&json) {
        Ok(state) => Ok(Some(state)),
        Err(err) => {
            tracing::warn!(
                run_id = %run_id,
                error = %err,
                "ignoring unparseable run_snapshots row; falling back to full event replay"
            );
            Ok(None)
        }
    }
}

fn events_after(conn: &Connection, run: &RunId, after_seq: u64) -> Result<Vec<Event>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT seq, at_ms, actor_json, body_json
         FROM events WHERE run_id = ?1 AND seq > ?2 ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map(
        params![run.as_str(), i64::try_from(after_seq).unwrap_or(i64::MAX)],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (seq_i, at_ms, actor_json, body_json) = row?;
        let seq = Seq::new(u64::try_from(seq_i).unwrap_or(1))?;
        let actor: Actor = serde_json::from_str(&actor_json)?;
        let body = deserialize_event_body(&body_json)?;
        out.push(Event {
            run: run.clone(),
            seq,
            at: Timestamp::from_millis(at_ms),
            actor,
            body,
        });
    }
    Ok(out)
}

fn map_token_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PersistedTokenRow> {
    Ok(PersistedTokenRow {
        id: r.get(0)?,
        name: r.get(1)?,
        hash_hex: r.get(2)?,
        role: r.get(3)?,
        project: r.get(4)?,
        purpose: r.get(5)?,
        revoked: r.get::<_, i64>(6)? != 0,
        used_once: r.get::<_, i64>(7)? != 0,
        local_person: r.get::<_, i64>(8)? != 0,
        expires_at_ms: r.get(9)?,
    })
}

pub(crate) fn total_failed_webhook_deliveries_on_conn(
    conn: &Connection,
) -> Result<u64, StoreError> {
    let total: i64 = conn
        .prepare_cached("SELECT COALESCE(SUM(failed_deliveries), 0) FROM webhooks")?
        .query_row([], |r| r.get(0))?;
    Ok(u64::try_from(total).unwrap_or(0))
}

fn map_webhook_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PersistedWebhookRow> {
    Ok(PersistedWebhookRow {
        name: r.get(0)?,
        url: r.get(1)?,
        secret: r.get(2)?,
        failed_deliveries: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
    })
}

fn map_outbox_delivery_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PersistedOutboxDelivery> {
    Ok(PersistedOutboxDelivery {
        id: r.get(0)?,
        webhook_name: r.get(1)?,
        event_position: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
        topic: r.get(3)?,
        payload: r.get(4)?,
        created_at_ms: r.get(5)?,
        attempts: u32::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
        next_attempt_at_ms: r.get(7)?,
        status: r.get(8)?,
        last_error: r.get(9)?,
    })
}
