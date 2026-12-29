//! Control-store-backed idempotent schedule registry, `.yunta/schedules.yaml` loader,
//! and overlap queue surviving daemon restarts.
//!
//! Each firing is keyed by `(schedule_name, fire_at_ms)` in `schedule_firings`
//! so a daemon restart never fires the same scheduled slot twice.

use std::path::Path;
use std::sync::Arc;

use yunta_domain::yaml::{parse_yaml, YamlNode, YamlValue};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{ScheduleCatchup, ScheduleEntry, ScheduleOverlap, ScheduleSetParams};
use yunta_store::backend::ControlStore;
use yunta_store::server_state::QueuedScheduleSlot;

use crate::cron::CronSchedule;

/// Result of atomically evaluating schedule ownership, overlap admission, and durable slot reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmittedScheduleSlot {
    /// Firing slot was already claimed or schedule generation advanced concurrently.
    AlreadyClaimed,
    /// Overlap policy `skip` suppressed the firing because a live or starting run exists.
    Skipped,
    /// Overlap policy `queue` deferred the firing into `schedule_queue`.
    Queued,
    /// Slot was claimed and durably reserved with a crash-recoverable `schedule_queue` entry.
    Reserved {
        entry: ScheduleEntry,
        generation: i64,
        run_id: String,
        queue_slot_id: i64,
    },
}

/// Persistent schedule registry backed durably by a [`ControlStore`].
pub struct ScheduleStore {
    store: Arc<ControlStore>,
}

impl ScheduleStore {
    /// Creates a durable schedule store backed by `store`.
    #[must_use]
    pub fn with_store(store: Arc<ControlStore>) -> Self {
        Self { store }
    }

    /// Lists all configured schedules ordered by name, skipping any unreadable rows with a warning.
    pub fn list(&self) -> Result<Vec<ScheduleEntry>, ProtocolError> {
        let rows = self
            .store
            .list_schedules_with_project()
            .map_err(store_err)?;
        let mut entries = Vec::with_capacity(rows.len());
        for (name, project_id, raw_json) in rows {
            match serde_json::from_str::<ScheduleEntry>(&raw_json) {
                Ok(mut entry) => {
                    entry.project = Some(project_id);
                    entries.push(entry);
                }
                Err(err) => {
                    tracing::warn!(
                        schedule = %name,
                        error = %err,
                        "skipping unreadable schedule row during list"
                    );
                }
            }
        }
        Ok(entries)
    }

    /// Lists all configured schedules alongside their authoritative owning `project_id` and
    /// monotonic `generation` so automatic cron ticks can fence claims against concurrent
    /// ownership reassignment.
    pub fn list_with_generation(&self) -> Result<Vec<(ScheduleEntry, String, i64)>, ProtocolError> {
        let rows = self
            .store
            .list_schedules_with_project_and_generation()
            .map_err(store_err)?;
        let mut entries = Vec::with_capacity(rows.len());
        for (name, project_id, raw_json, generation) in rows {
            match serde_json::from_str::<ScheduleEntry>(&raw_json) {
                Ok(mut entry) => {
                    entry.project = Some(project_id.clone());
                    entries.push((entry, project_id, generation));
                }
                Err(err) => {
                    tracing::warn!(
                        schedule = %name,
                        error = %err,
                        "skipping unreadable schedule row during list_with_generation"
                    );
                }
            }
        }
        Ok(entries)
    }

    /// Lists configured schedules optionally filtered to `project_id`.
    pub fn list_for_project(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<ScheduleEntry>, ProtocolError> {
        let mut entries = self.list()?;
        if let Some(proj) = project_id {
            entries.retain(|e| e.project.as_deref().unwrap_or("default") == proj);
        }
        Ok(entries)
    }

    /// Looks up one configured schedule by name.
    pub fn get(&self, name: &str) -> Result<Option<ScheduleEntry>, ProtocolError> {
        Ok(self.list()?.into_iter().find(|e| e.name == name))
    }

    /// Looks up one configured schedule by name alongside its authoritative owning `project_id`
    /// and monotonic `generation` directly from the control store.
    pub fn get_with_generation(
        &self,
        name: &str,
    ) -> Result<Option<(ScheduleEntry, String, i64)>, ProtocolError> {
        let Some((project_id, raw_json, generation)) = self
            .store
            .get_schedule_with_generation(name)
            .map_err(store_err)?
        else {
            return Ok(None);
        };
        let mut entry: ScheduleEntry = serde_json::from_str(&raw_json).map_err(|e| {
            tracing::error!(error = %e, "failed decoding stored schedule");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("serde"),
                "failed decoding stored schedule",
            )
        })?;
        if let Some(meta_proj) = entry
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if meta_proj != project_id {
                return Ok(None);
            }
        }
        entry.project = Some(project_id.clone());
        Ok(Some((entry, project_id, generation)))
    }

    /// Returns the durable owning `project_id` of schedule `name` directly from the control-store
    /// column, even if the serialized schedule JSON payload is unreadable.
    pub fn get_owner(&self, name: &str) -> Result<Option<String>, ProtocolError> {
        self.store.get_schedule_owner(name).map_err(store_err)
    }

    /// Validates the five-field cron expression, creates or updates a schedule entry,
    /// and persists it durably under its owning project (defaulting to `"default"`).
    pub fn set(&self, params: &ScheduleSetParams) -> Result<ScheduleEntry, ProtocolError> {
        let project = params
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        self.set_for_project(params, project)
    }

    /// Validates and persists a schedule entry explicitly bound to `project_id`.
    pub fn set_for_project(
        &self,
        params: &ScheduleSetParams,
        project_id: &str,
    ) -> Result<ScheduleEntry, ProtocolError> {
        self.set_for_project_scoped(params, project_id, None)
    }

    /// Validates and atomically persists a schedule entry bound to `project_id`, enforcing
    /// `allowed_project` ownership inside the storage upsert so concurrent cross-tenant writes
    /// cannot overwrite another project's schedule.
    pub fn set_for_project_scoped(
        &self,
        params: &ScheduleSetParams,
        project_id: &str,
        allowed_project: Option<&str>,
    ) -> Result<ScheduleEntry, ProtocolError> {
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

        let resolved_project = project_id.trim();
        let resolved_project = if resolved_project.is_empty() {
            "default"
        } else {
            resolved_project
        };
        if let Some(allowed) = allowed_project {
            if allowed != resolved_project {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!(
                        "token is scoped to project `{allowed}`; cannot modify schedule in project `{resolved_project}`"
                    ),
                ));
            }
        }
        let entry = ScheduleEntry {
            name: params.name.clone(),
            workflow: params.workflow.clone(),
            cron: params.cron.clone(),
            overlap: params.overlap,
            catchup: params.catchup,
            last_fired_ms: None,
            project: Some(resolved_project.to_string()),
        };
        let spec_json = serde_json::to_string(&entry).map_err(|e| {
            tracing::error!(error = %e, "failed encoding schedule");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("serde"),
                "failed encoding schedule",
            )
        })?;
        let Some(persisted_json) = self
            .store
            .upsert_schedule_scoped(&entry.name, resolved_project, allowed_project, &spec_json)
            .map_err(store_err)?
        else {
            let owner = self
                .store
                .get_schedule_owner(&entry.name)
                .map_err(store_err)?
                .unwrap_or_else(|| "another project".to_string());
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!(
                    "schedule `{}` belongs to project `{owner}`; cannot overwrite from project `{resolved_project}`",
                    entry.name
                ),
            ));
        };
        let mut persisted: ScheduleEntry = serde_json::from_str(&persisted_json).map_err(|e| {
            tracing::error!(error = %e, "failed decoding persisted schedule");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("serde"),
                "failed decoding persisted schedule",
            )
        })?;
        persisted.project = Some(resolved_project.to_string());
        Ok(persisted)
    }

    /// Removes a schedule and any queued overlap slots for it.
    pub fn remove(&self, name: &str) -> Result<(), ProtocolError> {
        self.remove_scoped(name, None)
    }

    /// Atomically removes schedule `name` only when it belongs to `allowed_project` (when set),
    /// preventing TOCTOU cross-tenant deletions.
    pub fn remove_scoped(
        &self,
        name: &str,
        allowed_project: Option<&str>,
    ) -> Result<(), ProtocolError> {
        match self
            .store
            .remove_schedule_scoped(name, allowed_project)
            .map_err(store_err)?
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(ProtocolError::not_found("schedule", name)),
            Err(owner) => Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("project_scope_denied"),
                format!("schedule `{name}` belongs to project `{owner}`"),
            )),
        }
    }

    /// Atomically claims the idempotency slot `(name, fire_at_ms)`.
    /// Returns `Ok(Some(entry))` if this slot has never fired before, or
    /// `Ok(None)` if it was already claimed (for example before a daemon restart).
    pub fn claim_slot(
        &self,
        name: &str,
        fire_at_ms: i64,
    ) -> Result<Option<ScheduleEntry>, ProtocolError> {
        self.claim_slot_scoped(name, fire_at_ms, None)
    }

    /// Atomically verifies schedule ownership against `allowed_project` (when `Some`) and claims
    /// `(name, fire_at_ms)` inside a single store transaction, updating `last_fired_ms` atomically
    /// inside the same transaction without a post-claim upsert.
    pub fn claim_slot_scoped(
        &self,
        name: &str,
        fire_at_ms: i64,
        allowed_project: Option<&str>,
    ) -> Result<Option<ScheduleEntry>, ProtocolError> {
        Ok(self
            .claim_slot_scoped_with_generation(name, fire_at_ms, allowed_project)?
            .map(|(entry, _)| entry))
    }

    /// Variant of [`Self::claim_slot_scoped`] that also returns the schedule's authoritative
    /// `generation` for binding deferred `overlap: queue` slots.
    pub fn claim_slot_scoped_with_generation(
        &self,
        name: &str,
        fire_at_ms: i64,
        allowed_project: Option<&str>,
    ) -> Result<Option<(ScheduleEntry, i64)>, ProtocolError> {
        self.claim_slot_fenced(name, fire_at_ms, allowed_project, None)
    }

    /// Atomically verifies `allowed_project` and optional `expected_generation` inside the
    /// database claim transaction, returning `Ok(None)` when the slot was already claimed or
    /// the schedule generation advanced concurrently.
    pub fn claim_slot_fenced(
        &self,
        name: &str,
        fire_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
    ) -> Result<Option<(ScheduleEntry, i64)>, ProtocolError> {
        let (project_id, raw_json, generation) = match self
            .store
            .claim_schedule_slot_scoped(name, fire_at_ms, allowed_project, expected_generation)
            .map_err(store_err)?
        {
            yunta_store::server_state::ClaimScheduleSlotResult::NotFound => {
                return Err(ProtocolError::not_found("schedule", name));
            }
            yunta_store::server_state::ClaimScheduleSlotResult::ForbiddenOwner(owner) => {
                return Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!("schedule `{name}` belongs to project `{owner}`"),
                ));
            }
            yunta_store::server_state::ClaimScheduleSlotResult::StaleGeneration
            | yunta_store::server_state::ClaimScheduleSlotResult::AlreadyClaimed => {
                return Ok(None);
            }
            yunta_store::server_state::ClaimScheduleSlotResult::Claimed {
                project_id,
                spec_json,
                generation,
            } => (project_id, spec_json, generation),
        };
        let mut entry: ScheduleEntry = serde_json::from_str(&raw_json).map_err(|e| {
            tracing::error!(error = %e, "failed decoding stored schedule");
            ProtocolError::new(
                ErrorCode::Internal,
                Some("serde"),
                "failed decoding stored schedule",
            )
        })?;
        entry.project = Some(project_id);
        Ok(Some((entry, generation)))
    }

    /// Atomically verifies `allowed_project` / `expected_generation`, evaluates overlap against
    /// live runs and in-flight starting firings, and either skips, queues, or reserves a
    /// crash-recoverable immediate firing slot.
    pub fn admit_slot_fenced(
        &self,
        name: &str,
        fire_at_ms: i64,
        queued_at_ms: i64,
        allowed_project: Option<&str>,
        expected_generation: Option<i64>,
        candidate_run_id: &str,
    ) -> Result<AdmittedScheduleSlot, ProtocolError> {
        let parse_entry =
            |project_id: String, raw_json: String| -> Result<ScheduleEntry, ProtocolError> {
                let mut entry: ScheduleEntry = serde_json::from_str(&raw_json).map_err(|e| {
                    tracing::error!(error = %e, "failed decoding stored schedule");
                    ProtocolError::new(
                        ErrorCode::Internal,
                        Some("serde"),
                        "failed decoding stored schedule",
                    )
                })?;
                entry.project = Some(project_id);
                Ok(entry)
            };
        match self
            .store
            .admit_schedule_slot_fenced(
                name,
                fire_at_ms,
                queued_at_ms,
                allowed_project,
                expected_generation,
                candidate_run_id,
            )
            .map_err(store_err)?
        {
            yunta_store::server_state::AdmitScheduleSlotResult::NotFound => {
                Err(ProtocolError::not_found("schedule", name))
            }
            yunta_store::server_state::AdmitScheduleSlotResult::ForbiddenOwner(owner) => {
                Err(ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some("project_scope_denied"),
                    format!("schedule `{name}` belongs to project `{owner}`"),
                ))
            }
            yunta_store::server_state::AdmitScheduleSlotResult::StaleGeneration
            | yunta_store::server_state::AdmitScheduleSlotResult::AlreadyClaimed => {
                Ok(AdmittedScheduleSlot::AlreadyClaimed)
            }
            yunta_store::server_state::AdmitScheduleSlotResult::Skipped { .. } => {
                Ok(AdmittedScheduleSlot::Skipped)
            }
            yunta_store::server_state::AdmitScheduleSlotResult::Queued { .. } => {
                Ok(AdmittedScheduleSlot::Queued)
            }
            yunta_store::server_state::AdmitScheduleSlotResult::Reserved {
                project_id,
                spec_json,
                generation,
                run_id,
                queue_slot_id,
            } => Ok(AdmittedScheduleSlot::Reserved {
                entry: parse_entry(project_id, spec_json)?,
                generation,
                run_id,
                queue_slot_id,
            }),
        }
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
        self.store
            .record_schedule_firing_run(name, fire_at_ms, run_id, status)
            .map_err(store_err)?;
        Ok(())
    }

    /// Atomically updates `schedule_firings` (never regressing terminal `'started'`) and
    /// optionally removes the matching `schedule_queue` slot inside one transaction.
    pub fn complete_firing_atomic(
        &self,
        name: &str,
        fire_at_ms: i64,
        run_id: Option<&str>,
        status: &str,
        delete_queue_slot_id: Option<i64>,
    ) -> Result<(), ProtocolError> {
        self.store
            .complete_schedule_firing_atomic(name, fire_at_ms, run_id, status, delete_queue_slot_id)
            .map_err(store_err)?;
        Ok(())
    }

    /// Durably reserves a deterministic `run_id` for a claimed `(name, fire_at_ms)` firing.
    pub fn reserve_firing_run(
        &self,
        name: &str,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<String, ProtocolError> {
        self.store
            .reserve_schedule_firing_run(name, fire_at_ms, candidate_run_id)
            .map_err(store_err)
    }

    /// Atomically verifies queued slot ownership/generation and reserves a durable `run_id`
    /// (or prunes an already-started slot) for exactly-once deferred schedule execution.
    pub fn reserve_deferred_firing(
        &self,
        slot_id: i64,
        schedule_name: &str,
        expected_project: &str,
        expected_generation: i64,
        fire_at_ms: i64,
        candidate_run_id: &str,
    ) -> Result<yunta_store::server_state::DeferredScheduleReservation, ProtocolError> {
        self.store
            .reserve_deferred_schedule_firing(
                slot_id,
                schedule_name,
                expected_project,
                expected_generation,
                fire_at_ms,
                candidate_run_id,
            )
            .map_err(store_err)
    }

    /// Persists an `overlap: queue` firing slot bound to `(project_id, schedule_generation)`.
    pub fn enqueue_slot(
        &self,
        name: &str,
        project_id: &str,
        schedule_generation: i64,
        fire_at_ms: i64,
        queued_at_ms: i64,
    ) -> Result<bool, ProtocolError> {
        self.store
            .enqueue_schedule_slot(
                name,
                project_id,
                schedule_generation,
                fire_at_ms,
                queued_at_ms,
            )
            .map_err(store_err)
    }

    /// Lists all pending queued overlap slots in FIFO order.
    pub fn list_queued_slots(&self) -> Result<Vec<QueuedScheduleSlot>, ProtocolError> {
        self.store.list_queued_schedule_slots().map_err(store_err)
    }

    /// Removes one processed queued overlap slot by id.
    pub fn delete_queued_slot(&self, id: i64) -> Result<(), ProtocolError> {
        self.store
            .delete_queued_schedule_slot(id)
            .map_err(store_err)
    }

    /// Loads declarative schedules from `<project_root>/.yunta/schedules.yaml` if present,
    /// registering each valid schedule while preserving any persisted `last_fired_ms`.
    pub fn load_project_schedules_yaml(&self, project_root: &Path) -> Result<usize, ProtocolError> {
        if !project_root.exists() {
            return Ok(0);
        }
        let path = yunta_engine::workflows::ensure_no_symlink_escape_under(
            project_root,
            &[".yunta", "schedules.yaml"],
        )?;
        if !path.is_file() {
            return Ok(0);
        }
        let raw = yunta_engine::workflows::read_confined_text_file(
            project_root,
            ".yunta/schedules.yaml",
        )?;
        let parsed = parse_yaml(&raw).map_err(|e| {
            let mut out = yunta_engine::engine::yaml_error_to_protocol(e);
            out.rule = Some("invalid_schedules_yaml".into());
            out
        })?;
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
    let project = yaml_str(val, "project")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(ScheduleSetParams {
        name,
        workflow,
        cron,
        overlap,
        catchup,
        project,
    })
}

fn store_err(err: yunta_store::traits::StoreError) -> ProtocolError {
    yunta_engine::engine::store_error_to_protocol(err)
}
