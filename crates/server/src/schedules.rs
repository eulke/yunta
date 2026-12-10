//! Idempotent schedule registry persisted across daemon restarts.
//!
//! Each firing is keyed by `(schedule_name, fire_at_ms)` so a daemon restart
//! never fires the same scheduled slot twice.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{ScheduleEntry, ScheduleSetParams};

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedSchedules {
    entries: BTreeMap<String, ScheduleEntry>,
    fired_keys: BTreeSet<String>,
}

/// Persistent schedule registry backed by a JSON file under the daemon data directory.
pub struct ScheduleStore {
    path: PathBuf,
    inner: Mutex<PersistedSchedules>,
}

impl ScheduleStore {
    /// Opens or creates a schedule store at `path`.
    pub fn open(path: &Path) -> Self {
        let loaded = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedSchedules>(&raw).ok())
            .unwrap_or_default();
        Self {
            path: path.to_path_buf(),
            inner: Mutex::new(loaded),
        }
    }

    /// Lists all configured schedules.
    pub fn list(&self) -> Result<Vec<ScheduleEntry>, ProtocolError> {
        let guard = self.inner.lock().map_err(|_| lock_err())?;
        Ok(guard.entries.values().cloned().collect())
    }

    /// Creates or updates a schedule entry and persists it.
    pub fn set(&self, params: &ScheduleSetParams) -> Result<ScheduleEntry, ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        let last_fired_ms = guard
            .entries
            .get(&params.name)
            .and_then(|e| e.last_fired_ms);
        let entry = ScheduleEntry {
            name: params.name.clone(),
            workflow: params.workflow.clone(),
            cron: params.cron.clone(),
            overlap: params.overlap,
            catchup: params.catchup,
            last_fired_ms,
        };
        guard.entries.insert(params.name.clone(), entry.clone());
        self.persist(&guard)?;
        Ok(entry)
    }

    /// Removes a schedule by name.
    pub fn remove(&self, name: &str) -> Result<(), ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if guard.entries.remove(name).is_none() {
            return Err(ProtocolError::not_found("schedule", name));
        }
        self.persist(&guard)?;
        Ok(())
    }

    /// Atomically claims the idempotency slot `(name, fire_at_ms)`.
    /// Returns `Ok(Some(entry))` if this slot has never fired before, or
    /// `Ok(None)` if it was already fired (for example before a restart).
    pub fn claim_slot(
        &self,
        name: &str,
        fire_at_ms: i64,
    ) -> Result<Option<ScheduleEntry>, ProtocolError> {
        let mut guard = self.inner.lock().map_err(|_| lock_err())?;
        if !guard.entries.contains_key(name) {
            return Err(ProtocolError::not_found("schedule", name));
        }
        let key = format!("{name}@{fire_at_ms}");
        if guard.fired_keys.contains(&key) {
            return Ok(None);
        }
        guard.fired_keys.insert(key);
        let Some(entry) = guard.entries.get_mut(name) else {
            return Err(ProtocolError::not_found("schedule", name));
        };
        entry.last_fired_ms = Some(fire_at_ms);
        let cloned = entry.clone();
        self.persist(&guard)?;
        Ok(Some(cloned))
    }

    fn persist(&self, state: &PersistedSchedules) -> Result<(), ProtocolError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        let raw = serde_json::to_string_pretty(state)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("serde"), e.to_string()))?;
        std::fs::write(&self.path, raw).map_err(io_err)?;
        Ok(())
    }
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "schedule store mutex poisoned",
    )
}

fn io_err(err: std::io::Error) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, Some("io"), err.to_string())
}
