//! SQLite-backed idempotent schedule registry, `.yunta/schedules.yaml` loader,
//! and overlap queue surviving daemon restarts.
//!
//! Each firing is keyed by `(schedule_name, fire_at_ms)` in `schedule_firings`
//! so a daemon restart never fires the same scheduled slot twice.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use yunta_domain::yaml::{parse_yaml, YamlNode, YamlValue};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{ScheduleCatchup, ScheduleEntry, ScheduleOverlap, ScheduleSetParams};
use yunta_store::server_state::QueuedScheduleSlot;
use yunta_store::sqlite::SqliteStore;

use crate::cron::CronSchedule;

#[derive(Default)]
struct MemorySchedules {
    entries: BTreeMap<String, ScheduleEntry>,
    fired_keys: BTreeSet<(String, i64)>,
    queue_seq: i64,
    queue: Vec<QueuedScheduleSlot>,
}

/// Persistent schedule registry backed by SQLite (or in-memory fallback for standalone tests).
pub struct ScheduleStore {
    store: Option<Arc<Mutex<SqliteStore>>>,
    memory: Mutex<MemorySchedules>,
}

impl Default for ScheduleStore {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl ScheduleStore {
    /// Creates an in-memory schedule store (for unit tests without a SQLite database).
    #[must_use]
    pub fn new_in_memory() -> Self {
        Self {
            store: None,
            memory: Mutex::new(MemorySchedules::default()),
        }
    }

    /// Creates a durable schedule store backed by `store`.
    #[must_use]
    pub fn with_store(store: Arc<Mutex<SqliteStore>>) -> Self {
        Self {
            store: Some(store),
            memory: Mutex::new(MemorySchedules::default()),
        }
    }

    /// Lists all configured schedules ordered by name.
    pub fn list(&self) -> Result<Vec<ScheduleEntry>, ProtocolError> {
        if let Some(ref db) = self.store {
            let rows = db
                .lock()
                .map_err(|_| lock_err())?
                .list_schedules()
                .map_err(store_err)?;
            let mut entries = Vec::with_capacity(rows.len());
            for (_, raw_json) in rows {
                let entry: ScheduleEntry = serde_json::from_str(&raw_json).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string())
                })?;
                entries.push(entry);
            }
            return Ok(entries);
        }
        let guard = self.memory.lock().map_err(|_| lock_err())?;
        Ok(guard.entries.values().cloned().collect())
    }

    /// Looks up one configured schedule by name.
    pub fn get(&self, name: &str) -> Result<Option<ScheduleEntry>, ProtocolError> {
        Ok(self.list()?.into_iter().find(|e| e.name == name))
    }

    /// Validates the five-field cron expression, creates or updates a schedule entry,
    /// and persists it durably.
    pub fn set(&self, params: &ScheduleSetParams) -> Result<ScheduleEntry, ProtocolError> {
        if params.name.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_schedule_name",
                "schedule name cannot be empty",
            ));
        }
        if params.workflow.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_schedule_workflow",
                "schedule workflow cannot be empty",
            ));
        }
        CronSchedule::parse(&params.cron)
            .map_err(|msg| ProtocolError::invalid("invalid_cron", msg))?;

        let existing = self.get(&params.name)?;
        let last_fired_ms = existing.and_then(|e| e.last_fired_ms);
        let entry = ScheduleEntry {
            name: params.name.clone(),
            workflow: params.workflow.clone(),
            cron: params.cron.clone(),
            overlap: params.overlap,
            catchup: params.catchup,
            last_fired_ms,
        };
        if let Some(ref db) = self.store {
            let spec_json = serde_json::to_string(&entry).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string())
            })?;
            db.lock()
                .map_err(|_| lock_err())?
                .upsert_schedule(&entry.name, "default", &spec_json)
                .map_err(store_err)?;
            return Ok(entry);
        }
        let mut guard = self.memory.lock().map_err(|_| lock_err())?;
        guard.entries.insert(params.name.clone(), entry.clone());
        Ok(entry)
    }

    /// Removes a schedule and any queued overlap slots for it.
    pub fn remove(&self, name: &str) -> Result<(), ProtocolError> {
        if let Some(ref db) = self.store {
            let removed = db
                .lock()
                .map_err(|_| lock_err())?
                .remove_schedule(name)
                .map_err(store_err)?;
            if !removed {
                return Err(ProtocolError::not_found("schedule", name));
            }
            return Ok(());
        }
        let mut guard = self.memory.lock().map_err(|_| lock_err())?;
        if guard.entries.remove(name).is_none() {
            return Err(ProtocolError::not_found("schedule", name));
        }
        guard.queue.retain(|q| q.schedule_name != name);
        Ok(())
    }

    /// Atomically claims the idempotency slot `(name, fire_at_ms)`.
    /// Returns `Ok(Some(entry))` if this slot has never fired before, or
    /// `Ok(None)` if it was already claimed (for example before a daemon restart).
    pub fn claim_slot(
        &self,
        name: &str,
        fire_at_ms: i64,
    ) -> Result<Option<ScheduleEntry>, ProtocolError> {
        if let Some(ref db) = self.store {
            let db_guard = db.lock().map_err(|_| lock_err())?;
            let rows = db_guard.list_schedules().map_err(store_err)?;
            let Some((_, raw_json)) = rows.into_iter().find(|(k, _)| k == name) else {
                return Err(ProtocolError::not_found("schedule", name));
            };
            let mut entry: ScheduleEntry = serde_json::from_str(&raw_json).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string())
            })?;
            let newly_claimed = db_guard
                .claim_schedule_slot(name, fire_at_ms)
                .map_err(store_err)?;
            if !newly_claimed {
                return Ok(None);
            }
            entry.last_fired_ms = Some(
                entry
                    .last_fired_ms
                    .map_or(fire_at_ms, |prev| prev.max(fire_at_ms)),
            );
            let spec_json = serde_json::to_string(&entry).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string())
            })?;
            db_guard
                .upsert_schedule(&entry.name, "default", &spec_json)
                .map_err(store_err)?;
            return Ok(Some(entry));
        }
        let mut guard = self.memory.lock().map_err(|_| lock_err())?;
        if !guard.entries.contains_key(name) {
            return Err(ProtocolError::not_found("schedule", name));
        }
        let key = (name.to_string(), fire_at_ms);
        if guard.fired_keys.contains(&key) {
            return Ok(None);
        }
        guard.fired_keys.insert(key);
        let Some(mem_entry) = guard.entries.get_mut(name) else {
            return Err(ProtocolError::not_found("schedule", name));
        };
        mem_entry.last_fired_ms = Some(
            mem_entry
                .last_fired_ms
                .map_or(fire_at_ms, |prev| prev.max(fire_at_ms)),
        );
        Ok(Some(mem_entry.clone()))
    }

    /// Records the resulting run id and firing status (`started`, `skipped`, `queued`, `failed`)
    /// for a previously claimed `(name, fire_at_ms)` slot.
    pub fn record_firing_outcome(
        &self,
        name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
    ) -> Result<(), ProtocolError> {
        if let Some(ref db) = self.store {
            db.lock()
                .map_err(|_| lock_err())?
                .record_schedule_firing_run(name, fire_at_ms, run_id, status)
                .map_err(store_err)?;
        }
        Ok(())
    }

    /// Persists an `overlap: queue` firing slot awaiting completion of a prior active run.
    pub fn enqueue_slot(
        &self,
        name: &str,
        fire_at_ms: i64,
        queued_at_ms: i64,
    ) -> Result<bool, ProtocolError> {
        if let Some(ref db) = self.store {
            return db
                .lock()
                .map_err(|_| lock_err())?
                .enqueue_schedule_slot(name, fire_at_ms, queued_at_ms)
                .map_err(store_err);
        }
        let mut guard = self.memory.lock().map_err(|_| lock_err())?;
        if guard
            .queue
            .iter()
            .any(|q| q.schedule_name == name && q.fire_at_ms == fire_at_ms)
        {
            return Ok(false);
        }
        guard.queue_seq = guard.queue_seq.saturating_add(1);
        let id = guard.queue_seq;
        guard.queue.push(QueuedScheduleSlot {
            id,
            schedule_name: name.to_string(),
            fire_at_ms,
            queued_at_ms,
        });
        Ok(true)
    }

    /// Lists all pending queued overlap slots in FIFO order.
    pub fn list_queued_slots(&self) -> Result<Vec<QueuedScheduleSlot>, ProtocolError> {
        if let Some(ref db) = self.store {
            return db
                .lock()
                .map_err(|_| lock_err())?
                .list_queued_schedule_slots()
                .map_err(store_err);
        }
        let guard = self.memory.lock().map_err(|_| lock_err())?;
        Ok(guard.queue.clone())
    }

    /// Removes one processed queued overlap slot by id.
    pub fn delete_queued_slot(&self, id: i64) -> Result<(), ProtocolError> {
        if let Some(ref db) = self.store {
            return db
                .lock()
                .map_err(|_| lock_err())?
                .delete_queued_schedule_slot(id)
                .map_err(store_err);
        }
        let mut guard = self.memory.lock().map_err(|_| lock_err())?;
        guard.queue.retain(|q| q.id != id);
        Ok(())
    }

    /// Loads declarative schedules from `<project_root>/.yunta/schedules.yaml` if present,
    /// registering each valid schedule while preserving any persisted `last_fired_ms`.
    pub fn load_project_schedules_yaml(&self, project_root: &Path) -> Result<usize, ProtocolError> {
        let path = project_root.join(".yunta/schedules.yaml");
        if !path.is_file() {
            return Ok(0);
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("io"), e.to_string()))?;
        let parsed = parse_yaml(&raw)
            .map_err(|e| ProtocolError::invalid("invalid_schedules_yaml", e.to_string()))?;
        let specs = parse_schedules_yaml_node(&parsed)?;
        let mut count = 0usize;
        for spec in specs {
            self.set(&spec)?;
            count += 1;
        }
        Ok(count)
    }
}

fn parse_schedules_yaml_node(doc: &YamlNode) -> Result<Vec<ScheduleSetParams>, ProtocolError> {
    let mut out = Vec::new();
    match &doc.value {
        YamlValue::Mapping(root) => {
            if let Some((_, node)) = root.get("schedules") {
                match &node.value {
                    YamlValue::Sequence(items) => {
                        for item in items {
                            out.push(parse_one_schedule_item(None, item)?);
                        }
                    }
                    YamlValue::Mapping(map) => {
                        for (name, (_, val)) in map {
                            out.push(parse_one_schedule_item(Some(name.as_str()), val)?);
                        }
                    }
                    _ => {
                        return Err(ProtocolError::invalid(
                            "invalid_schedules_yaml",
                            "`schedules` must be a list or mapping",
                        ));
                    }
                }
            } else {
                for (name, (_, val)) in root {
                    out.push(parse_one_schedule_item(Some(name.as_str()), val)?);
                }
            }
        }
        YamlValue::Sequence(items) => {
            for item in items {
                out.push(parse_one_schedule_item(None, item)?);
            }
        }
        YamlValue::Null => {}
        _ => {
            return Err(ProtocolError::invalid(
                "invalid_schedules_yaml",
                "`.yunta/schedules.yaml` must be a YAML mapping or list",
            ));
        }
    }
    Ok(out)
}

fn yaml_str<'a>(val: &'a YamlNode, key: &str) -> Option<&'a str> {
    let YamlValue::Mapping(map) = &val.value else {
        return None;
    };
    map.get(key).and_then(|(_, node)| match &node.value {
        YamlValue::String(s) => Some(s.as_str()),
        _ => None,
    })
}

fn parse_one_schedule_item(
    key_name: Option<&str>,
    val: &YamlNode,
) -> Result<ScheduleSetParams, ProtocolError> {
    if !matches!(val.value, YamlValue::Mapping(_)) {
        return Err(ProtocolError::invalid(
            "invalid_schedules_yaml",
            "each schedule entry must be a YAML mapping",
        ));
    }
    let name = yaml_str(val, "name")
        .or(key_name)
        .ok_or_else(|| {
            ProtocolError::invalid("invalid_schedules_yaml", "schedule entry missing `name`")
        })?
        .to_string();
    let workflow = yaml_str(val, "workflow")
        .ok_or_else(|| {
            ProtocolError::invalid(
                "invalid_schedules_yaml",
                format!("schedule `{name}` missing `workflow`"),
            )
        })?
        .to_string();
    let cron = yaml_str(val, "cron")
        .ok_or_else(|| {
            ProtocolError::invalid(
                "invalid_schedules_yaml",
                format!("schedule `{name}` missing `cron`"),
            )
        })?
        .to_string();
    let overlap = match yaml_str(val, "overlap") {
        None | Some("skip") => ScheduleOverlap::Skip,
        Some("queue") => ScheduleOverlap::Queue,
        Some("allow") => ScheduleOverlap::Allow,
        Some(other) => {
            return Err(ProtocolError::invalid(
                "invalid_schedules_yaml",
                format!("schedule `{name}` has invalid `overlap: {other}` (expected skip, queue, or allow)"),
            ));
        }
    };
    let catchup = match yaml_str(val, "catchup") {
        None | Some("skip") => ScheduleCatchup::Skip,
        Some("once") => ScheduleCatchup::Once,
        Some(other) => {
            return Err(ProtocolError::invalid(
                "invalid_schedules_yaml",
                format!("schedule `{name}` has invalid `catchup: {other}` (expected skip or once)"),
            ));
        }
    };
    Ok(ScheduleSetParams {
        name,
        workflow,
        cron,
        overlap,
        catchup,
    })
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "schedule store mutex poisoned",
    )
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("store"), err.to_string())
}
