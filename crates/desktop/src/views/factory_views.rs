//! On-demand control-plane workstation views (`Start Run`, `Work`, `Health`,
//! `Knowledge`, `Settings`, `Migrations`, `Packs`, and `Providers`) reachable
//! via `Cmd+K`, `Cmd+N`, or `Cmd+,`.
//!
//! Every view honors all seven [`OperationalState`] modes (including calm
//! `PolicyOff` notices and `ReadOnly` / non-Admin mutation locks) and renders
//! Health telemetry with GPU `PathBuilder` charts paired with a tabular toggle.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, point, prelude::*, px, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla,
    PathBuilder, Pixels, Render, SharedString, Window,
};
use surco_tokens::{RadiusStep, Space, Tone, TypeRole};
use yunta_domain::event::RunStatus;
use yunta_domain::id::RunId;
use yunta_domain::initiative::{InitiativeStageStatus, InitiativeState};
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind};
use yunta_domain::learning::LearningProposalStatus;
use yunta_domain::merge_queue::{MergeQueueItemState, MergeQueueMode};
use yunta_domain::metrics::{
    EconomicsMetrics, FlowMetrics, HarnessHealthMetrics, QualityReworkMetrics,
};
use yunta_protocol::methods::{Method, ProbeRowTone, ProbeStepState, ProviderProbeResult};
use yunta_protocol::views::{
    DaemonNoticeTone, DaemonStatusView, ExpectedRevision, InputCheckError, MigrationSeverity,
    ModelDiscoverySource, PendingMigrationView, PreflightIssue, PreflightIssueKind,
    ProjectInitView, ProviderModelCatalogView, RemediationAction, WorkflowInputKind,
    WorkflowInputView,
};

use crate::connection::DaemonConnection;
use crate::syntax::{build_unified_diff, highlight_lines_for_language, DiffLineKind, LanguageId};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::confirmation::ConfirmationSheet;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    format_migration_domain, format_migration_risk, format_run_status, run_status_glyph,
    ConfigScope, DesktopStore, FactorySection, OperationalState, ProviderProbe, WindowOrigin,
    WorkSubtab, CONFIRMATION_ARM_LOCK_MS,
};

/// Top header strip height inside factory control-plane views (`36px`).
const FACTORY_HEADER_PX: f32 = 36.0;

/// GPU bar-chart height in logical pixels inside Health quadrant cards (`64px`).
const HEALTH_CHART_HEIGHT_PX: f32 = 64.0;

/// Maximum highlighted lines displayed in the Settings YAML preview (`300` lines).
const MAX_SETTINGS_PREVIEW_LINES: usize = 300;

/// Caps diff/SQL preview lines per migration card so large patches remain scannable without layout lag.
const MAX_MIGRATION_CARD_PREVIEW_LINES: usize = 80;

/// Two-step inline confirmation arm for destructive control-plane mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingDestructiveAction {
    /// Stops an active or waiting run.
    StopRun(RunId),
    /// Deletes a stopped, finished, or closed run.
    DeleteRun(RunId),
    /// Evicts a queued pull request from the merge queue.
    EvictQueueItem(String),
    /// Aborts a multi-repository initiative.
    AbortInitiative(String),
    /// Overwrites a conflicting configuration scope with the current draft.
    OverwriteConfig(ConfigScope),
}

/// Stateful GPUI entity rendering all eight on-demand factory control-plane views.
pub struct FactoryWorkspaceView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    confirmation: Option<Entity<ConfirmationSheet>>,
    origin: WindowOrigin,
    active_section: FactorySection,
    focus: FocusHandle,
    start_workflow_input: Entity<TextInput>,
    start_request_input: Entity<TextInput>,
    start_input_entities: BTreeMap<(String, String), Entity<TextInput>>,
    last_start_workflow: String,
    last_start_request: String,
    last_start_inputs: BTreeMap<String, String>,
    knowledge_search_input: Entity<TextInput>,
    settings_input: Entity<TextInput>,
    last_settings_scope: ConfigScope,
    last_settings_yaml: String,
    last_daemon_id: String,
    pending_destructive: Option<(PendingDestructiveAction, Instant)>,
    _destructive_unlock_task: Option<gpui::Task<()>>,
}

impl Focusable for FactoryWorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FactoryWorkspaceView {
    /// Creates a new [`FactoryWorkspaceView`] observing `store` and `connection`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let start_workflow_input = cx.new(|cx| {
            TextInput::new(
                "Workflow name (Enter to check preflight)...",
                false,
                theme,
                cx,
            )
        });
        let start_request_input = cx.new(|cx| {
            TextInput::new(
                "Describe the change or task for this run...",
                true,
                theme,
                cx,
            )
            .with_submit_on_enter(false)
        });
        let knowledge_search_input = cx.new(|cx| {
            TextInput::new(
                "Search authorized knowledge sources (Enter to search)...",
                false,
                theme,
                cx,
            )
        });
        let settings_input = cx.new(|cx| {
            TextInput::new("YAML configuration...", true, theme, cx).with_submit_on_enter(false)
        });

        let conn_wf = connection.clone();
        cx.subscribe(
            &start_workflow_input,
            move |this, _, event, cx| match event {
                TextInputEvent::Changed(wf) => {
                    this.last_start_workflow = wf.clone();
                    conn_wf.update(cx, |c, cx| {
                        c.invalidate_preflight_for_workflow_edit(wf.clone(), cx);
                    });
                }
                TextInputEvent::Submitted(wf) => {
                    this.last_start_workflow = wf.clone();
                    conn_wf.update(cx, |c, cx| c.run_preflight(wf.clone(), cx));
                }
                TextInputEvent::Cancelled => {}
            },
        )
        .detach();

        let store_req = store.clone();
        cx.subscribe(&start_request_input, move |this, _, event, cx| {
            if let TextInputEvent::Changed(req) = event {
                this.last_start_request = req.clone();
                store_req.update(cx, |s, cx| {
                    s.start_run_request = req.clone();
                    cx.notify();
                });
            }
        })
        .detach();

        let store_k = store.clone();
        let conn_k = connection.clone();
        cx.subscribe(
            &knowledge_search_input,
            move |_this, _, event, cx| match event {
                TextInputEvent::Changed(q) => {
                    store_k.update(cx, |s, _| s.knowledge_query = q.clone());
                }
                TextInputEvent::Submitted(q) => {
                    store_k.update(cx, |s, _| s.knowledge_query = q.clone());
                    conn_k.update(cx, |c, cx| c.search_knowledge(q.clone(), cx));
                }
                TextInputEvent::Cancelled => {}
            },
        )
        .detach();

        let store_s = store.clone();
        cx.subscribe(&settings_input, move |this, _, event, cx| {
            if let TextInputEvent::Changed(text) = event {
                let (scope, can_edit) = {
                    let s = store_s.read(cx);
                    let sc = s.active_settings_scope;
                    (sc, s.can_edit_config(sc))
                };
                if !can_edit {
                    return;
                }
                this.last_settings_yaml = text.clone();
                store_s.update(cx, |s, cx| {
                    if s.edit_config_draft(scope, text.clone()) {
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        cx.observe(&store, |this, store, cx| {
            let (theme, daemon_id) = {
                let s = store.read(cx);
                (s.theme, s.active_daemon.id.clone())
            };
            let daemon_changed = this.last_daemon_id != daemon_id;
            if daemon_changed {
                this.last_daemon_id = daemon_id;
                this.disarm_destructive();
                this.last_start_workflow.clear();
                this.last_start_request.clear();
                this.start_input_entities.clear();
                this.last_start_inputs.clear();
                this.last_settings_yaml.clear();
                this.knowledge_search_input.update(cx, |i, cx| i.clear(cx));
                this.start_workflow_input.update(cx, |i, cx| i.clear(cx));
                this.start_request_input.update(cx, |i, cx| i.clear(cx));
                this.settings_input.update(cx, |i, cx| i.clear(cx));
            }
            this.start_workflow_input
                .update(cx, |i, _| i.set_theme(theme));
            this.start_request_input
                .update(cx, |i, _| i.set_theme(theme));
            this.knowledge_search_input
                .update(cx, |i, _| i.set_theme(theme));
            this.settings_input.update(cx, |i, _| i.set_theme(theme));
            this.sync_settings_input(cx);
            this.sync_start_run_inputs(cx);
            this.prune_stale_destructive_arm(cx);
            cx.notify();
        })
        .detach();

        let initial_daemon_id = store.read(cx).active_daemon.id.clone();
        Self {
            store,
            connection,
            confirmation: None,
            origin: WindowOrigin::Main,
            active_section: FactorySection::Work,
            focus: cx.focus_handle(),
            start_workflow_input,
            start_request_input,
            start_input_entities: BTreeMap::new(),
            last_start_workflow: String::new(),
            last_start_request: String::new(),
            last_start_inputs: BTreeMap::new(),
            knowledge_search_input,
            settings_input,
            last_settings_scope: ConfigScope::Project,
            last_settings_yaml: String::new(),
            last_daemon_id: initial_daemon_id,
            pending_destructive: None,
            _destructive_unlock_task: None,
        }
    }

    /// Attaches the owning window's Layer 2 [`ConfirmationSheet`] so migration actions
    /// arm and focus the confirmation dialog directly in the originating window.
    #[must_use]
    pub fn with_confirmation(
        mut self,
        confirmation: Entity<ConfirmationSheet>,
        origin: WindowOrigin,
    ) -> Self {
        self.confirmation = Some(confirmation);
        self.origin = origin;
        self
    }

    /// Binds this entity to `section` and keeps Settings and Start Run inputs synchronized.
    pub fn bind_section(&mut self, section: FactorySection, cx: &mut Context<Self>) {
        if self.active_section != section {
            self.disarm_destructive();
        }
        self.active_section = section;
        if section == FactorySection::Settings {
            self.sync_settings_input(cx);
        } else if section == FactorySection::StartRun {
            self.sync_start_run_inputs(cx);
        }
    }

    /// Returns the Start Run workflow text input entity.
    #[must_use]
    pub fn start_workflow_input(&self) -> &Entity<TextInput> {
        &self.start_workflow_input
    }

    /// Returns the Start Run request text input entity.
    #[must_use]
    pub fn start_request_input(&self) -> &Entity<TextInput> {
        &self.start_request_input
    }

    /// Returns a managed custom Start Run text input entity by `(workflow, input_name)`.
    #[must_use]
    pub fn start_input_entity(&self, workflow: &str, name: &str) -> Option<&Entity<TextInput>> {
        self.start_input_entities
            .get(&(workflow.to_string(), name.to_string()))
    }

    /// Returns the number of managed custom Start Run text input entities.
    #[must_use]
    pub fn start_input_entity_count(&self) -> usize {
        self.start_input_entities.len()
    }

    /// Launches the currently preflight-validated Start Run workflow using live store inputs.
    pub fn trigger_start_run(&self, cx: &mut Context<Self>) {
        let (wf_live, req_live, inputs_live, allowed) = {
            let s = self.store.read(cx);
            let wf = s.effective_start_workflow();
            let matching_preflight = s.start_preflight.as_ref().filter(|p| p.workflow == wf);
            let ready = !wf.is_empty() && matching_preflight.is_some_and(|p| p.ok);
            let input_errors = s.start_run_input_errors();
            let ok = s.can_start_run()
                && !s.start_run_preflight_loading
                && !s.start_run_submitting
                && ready
                && input_errors.is_empty();
            let mut filtered_inputs = BTreeMap::new();
            if let Some(preflight) = matching_preflight {
                for inp in &preflight.inputs {
                    if inp.is_request {
                        continue;
                    }
                    if let Some(raw) = s.start_run_inputs.get(&inp.name) {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            filtered_inputs.insert(inp.name.clone(), trimmed.to_string());
                        }
                    }
                }
            }
            (wf, s.start_run_request.clone(), filtered_inputs, ok)
        };
        if allowed {
            self.connection.update(cx, |c, cx| {
                c.start_run(wf_live, req_live, inputs_live, cx);
            });
        }
    }

    fn arm_migration_sheet(
        &self,
        items: Vec<PendingMigrationView>,
        include_advisory: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.origin;
        let armed = self.store.update(cx, |s, cx| {
            s.arm_migration_confirmation(items, include_advisory, origin, Instant::now());
            cx.notify();
            s.armed_migration_confirmation
                .as_ref()
                .is_some_and(|a| a.source_window == origin)
        });
        if armed {
            if let Some(ref sheet) = self.confirmation {
                sheet.update(cx, |sh, cx| sh.focus_dialog(window, cx));
            }
        }
    }

    /// Arms a two-step inline confirmation for `action` with a minimum arm-lock window.
    pub fn arm_destructive(&mut self, action: PendingDestructiveAction, cx: &mut Context<Self>) {
        self.pending_destructive = Some((action, Instant::now()));
        self._destructive_unlock_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 10))
                .await;
            // best-effort: factory view may have been dropped before the lock window elapsed.
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        cx.notify();
    }

    /// Disarms any pending destructive inline confirmation.
    pub fn disarm_destructive(&mut self) {
        self.pending_destructive = None;
        self._destructive_unlock_task = None;
    }

    /// Returns the currently armed destructive action, if any.
    pub fn armed_destructive(&self) -> Option<&PendingDestructiveAction> {
        self.pending_destructive.as_ref().map(|(a, _)| a)
    }

    /// Returns the timestamp when the current destructive action was armed, if any.
    pub fn armed_destructive_at(&self) -> Option<Instant> {
        self.pending_destructive.as_ref().map(|(_, at)| *at)
    }

    fn armed_state_for(&self, action: &PendingDestructiveAction) -> Option<bool> {
        self.pending_destructive
            .as_ref()
            .filter(|(a, _)| a == action)
            .map(|(_, at)| at.elapsed() >= Duration::from_millis(CONFIRMATION_ARM_LOCK_MS))
    }

    fn is_destructive_target_valid(&self, action: &PendingDestructiveAction, cx: &App) -> bool {
        let s = self.store.read(cx);
        if s.is_read_only() {
            return false;
        }
        match action {
            PendingDestructiveAction::StopRun(rid) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::Runs
                    && s.runs.iter().any(|r| {
                        &r.id == rid && matches!(r.status, RunStatus::Running | RunStatus::Waiting)
                    })
            }
            PendingDestructiveAction::DeleteRun(rid) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::Runs
                    && s.runs.iter().any(|r| {
                        &r.id == rid
                            && matches!(
                                r.status,
                                RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed
                            )
                    })
            }
            PendingDestructiveAction::EvictQueueItem(item_id) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::MergeQueue
                    && s.merge_queue
                        .as_ref()
                        .is_some_and(|mq| mq.items.iter().any(|it| &it.item_id == item_id))
            }
            PendingDestructiveAction::AbortInitiative(init_id) => {
                self.active_section == FactorySection::Work
                    && s.work_subtab == WorkSubtab::Initiatives
                    && s.initiatives.iter().any(|it| &it.id == init_id)
            }
            PendingDestructiveAction::OverwriteConfig(scope) => {
                self.active_section == FactorySection::Settings
                    && s.active_settings_scope == *scope
                    && s.can_edit_config(*scope)
                    && s.config_editors
                        .get(scope)
                        .is_some_and(|e| !e.read_only && e.conflict_notice.is_some())
            }
        }
    }

    fn prune_stale_destructive_arm(&mut self, cx: &App) {
        if let Some((ref action, _)) = self.pending_destructive {
            if !self.is_destructive_target_valid(action, cx) {
                self.disarm_destructive();
            }
        }
    }

    /// Executes an armed destructive confirmation if the arm-lock delay elapsed and target holds.
    pub fn try_confirm_destructive(
        &mut self,
        expected: &PendingDestructiveAction,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((ref armed_action, armed_at)) = self.pending_destructive else {
            return false;
        };
        if armed_action != expected {
            return false;
        }
        if now.saturating_duration_since(armed_at) < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
        {
            return false;
        }
        if !self.is_destructive_target_valid(expected, cx) {
            self.disarm_destructive();
            cx.notify();
            return false;
        }
        let action = expected.clone();
        self.disarm_destructive();
        match action {
            PendingDestructiveAction::StopRun(run_id) => {
                self.connection.update(cx, |c, cx| {
                    c.run_lifecycle_action(Method::RunStop, run_id, cx)
                });
            }
            PendingDestructiveAction::DeleteRun(run_id) => {
                self.connection.update(cx, |c, cx| {
                    c.run_lifecycle_action(Method::RunDelete, run_id, cx)
                });
            }
            PendingDestructiveAction::EvictQueueItem(item_id) => {
                self.connection.update(cx, |c, cx| {
                    c.merge_queue_action(Method::MergeQueueEvict, item_id, cx)
                });
            }
            PendingDestructiveAction::AbortInitiative(init_id) => {
                self.connection.update(cx, |c, cx| {
                    c.initiative_action(Method::InitiativeAbort, init_id, cx)
                });
            }
            PendingDestructiveAction::OverwriteConfig(scope) => {
                let save_req = self.store.read(cx).config_editors.get(&scope).map(|ed| {
                    let expected_rev = match &ed.conflict_found_revision {
                        Some(Some(r)) => ExpectedRevision::Revision { sha256: r.clone() },
                        Some(None) => ExpectedRevision::Absent,
                        None => match &ed.revision {
                            Some(r) => ExpectedRevision::Revision { sha256: r.clone() },
                            None => ExpectedRevision::Absent,
                        },
                    };
                    (ed.draft_source.clone(), expected_rev)
                });
                if let Some((draft, expected_rev)) = save_req {
                    self.connection.update(cx, |c, cx| {
                        c.save_config_scope(scope, draft, expected_rev, cx)
                    });
                }
            }
        }
        cx.notify();
        true
    }

    fn sync_settings_input(&mut self, cx: &mut Context<Self>) {
        let (scope, text, read_only, can_edit, is_remote) = {
            let s = self.store.read(cx);
            let sc = s.active_settings_scope;
            let ed = s.config_editors.get(&sc);
            (
                sc,
                ed.map(|e| e.draft_source.clone()).unwrap_or_default(),
                ed.is_none_or(|e| e.read_only),
                s.can_edit_config(sc),
                s.active_daemon.is_remote,
            )
        };
        let disabled = read_only || !can_edit;
        let placeholder = if scope == ConfigScope::Organization {
            "Read-only organization ceiling"
        } else if scope == ConfigScope::Person && is_remote {
            "Personal config is available only on a local daemon"
        } else if !can_edit {
            "Administrator role is required to edit configuration"
        } else {
            "YAML configuration..."
        };
        let scope_changed = scope != self.last_settings_scope;
        if scope_changed || text != self.last_settings_yaml {
            self.last_settings_scope = scope;
            self.last_settings_yaml = text.clone();
            self.settings_input.update(cx, |inp, cx| {
                inp.set_disabled(disabled, Some(placeholder.to_string()));
                if scope_changed {
                    inp.reset_text(text, cx);
                } else {
                    inp.set_text(text, cx);
                }
            });
        } else {
            self.settings_input.update(cx, |inp, _| {
                inp.set_disabled(disabled, Some(placeholder.to_string()))
            });
        }
    }

    fn sync_start_run_inputs(&mut self, cx: &mut Context<Self>) {
        let (wf, req, can_start, theme, active_wf, declared_text_inputs) = {
            let s = self.store.read(cx);
            let active_wf = s.effective_start_workflow();
            let declared_text_inputs: Vec<(WorkflowInputView, String)> = s
                .start_preflight
                .as_ref()
                .filter(|p| p.workflow == active_wf)
                .map(|p| {
                    p.inputs
                        .iter()
                        .filter(|inp| {
                            !inp.is_request
                                && matches!(
                                    inp.kind,
                                    WorkflowInputKind::Text
                                        | WorkflowInputKind::Int
                                        | WorkflowInputKind::Document { .. }
                                )
                        })
                        .map(|inp| {
                            let desired =
                                s.effective_start_input_value(inp).unwrap_or("").to_string();
                            (inp.clone(), desired)
                        })
                        .collect()
                })
                .unwrap_or_default();
            (
                s.start_run_workflow.clone(),
                s.start_run_request.clone(),
                s.can_start_run(),
                s.theme,
                active_wf,
                declared_text_inputs,
            )
        };
        if wf != self.last_start_workflow {
            self.last_start_workflow = wf.clone();
            self.start_workflow_input.update(cx, |inp, cx| {
                inp.set_disabled(!can_start, None);
                inp.set_text(wf, cx);
            });
        } else {
            self.start_workflow_input
                .update(cx, |inp, _| inp.set_disabled(!can_start, None));
        }
        if req != self.last_start_request {
            self.last_start_request = req.clone();
            self.start_request_input.update(cx, |inp, cx| {
                inp.set_disabled(!can_start, None);
                inp.set_text(req, cx);
            });
        } else {
            self.start_request_input
                .update(cx, |inp, _| inp.set_disabled(!can_start, None));
        }

        let active_keys: BTreeSet<(String, String)> = declared_text_inputs
            .iter()
            .map(|(inp, _)| (active_wf.clone(), inp.name.clone()))
            .collect();
        let active_names: BTreeSet<String> = declared_text_inputs
            .iter()
            .map(|(inp, _)| inp.name.clone())
            .collect();
        self.start_input_entities
            .retain(|key, _| active_keys.contains(key));
        self.last_start_inputs
            .retain(|name, _| active_names.contains(name));

        for (inp, desired) in declared_text_inputs {
            let key = (active_wf.clone(), inp.name.clone());
            if let Some(entity) = self.start_input_entities.get(&key) {
                let last_seen = self
                    .last_start_inputs
                    .get(&inp.name)
                    .map(String::as_str)
                    .unwrap_or("");
                if desired.as_str() != last_seen {
                    self.last_start_inputs
                        .insert(inp.name.clone(), desired.clone());
                    entity.update(cx, |ti, cx| {
                        ti.set_theme(theme);
                        ti.set_disabled(!can_start, None);
                        ti.set_text(desired, cx);
                    });
                } else {
                    entity.update(cx, |ti, _| {
                        ti.set_theme(theme);
                        ti.set_disabled(!can_start, None);
                    });
                }
            } else {
                let multiline = matches!(inp.kind, WorkflowInputKind::Document { .. });
                let placeholder = inp
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| match inp.kind {
                        WorkflowInputKind::Int => "Enter an integer...".to_string(),
                        WorkflowInputKind::Document { .. } => "Enter document...".to_string(),
                        _ => format!("Enter {}...", inp.name),
                    });
                let entity = cx.new(|cx| {
                    TextInput::new(placeholder, multiline, theme, cx).with_submit_on_enter(false)
                });
                entity.update(cx, |ti, cx| {
                    ti.set_disabled(!can_start, None);
                    if !desired.is_empty() {
                        ti.set_text(desired.clone(), cx);
                    }
                });
                self.last_start_inputs.insert(inp.name.clone(), desired);
                let store_inp = self.store.clone();
                let name_for_sub = inp.name.clone();
                cx.subscribe(&entity, move |this, _, event, cx| {
                    if let TextInputEvent::Changed(text) = event {
                        this.last_start_inputs
                            .insert(name_for_sub.clone(), text.clone());
                        store_inp.update(cx, |s, cx| {
                            s.start_run_inputs
                                .insert(name_for_sub.clone(), text.clone());
                            cx.notify();
                        });
                    }
                })
                .detach();
                self.start_input_entities.insert(key, entity);
            }
        }
    }

    fn render_start_run(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (
            workflows,
            active_wf,
            preflight_opt,
            preflight_loading,
            start_submitting,
            start_err,
            init_preview,
            init_preview_loading,
            init_submitting,
            init_show_yaml,
            can_start,
            is_read_only,
            connected_role_known,
            is_admin,
            maintenance_reason,
            input_errors,
            optional_expanded,
            effective_inputs,
        ) = {
            let s = self.store.read(cx);
            let active_wf = s.effective_start_workflow();
            let effective_inputs: BTreeMap<String, String> = s
                .start_preflight
                .as_ref()
                .filter(|p| p.workflow == active_wf)
                .map(|p| {
                    p.inputs
                        .iter()
                        .filter(|inp| !inp.is_request)
                        .filter_map(|inp| {
                            s.effective_start_input_value(inp)
                                .map(|v| (inp.name.clone(), v.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            (
                s.workflows.clone(),
                active_wf,
                s.start_preflight.clone(),
                s.start_run_preflight_loading,
                s.start_run_submitting,
                s.start_run_error.clone(),
                s.init_preview.clone(),
                s.init_preview_loading,
                s.init_submitting,
                s.init_show_yaml,
                s.can_start_run(),
                s.is_read_only(),
                s.connected_role.is_some(),
                s.is_admin(),
                s.maintenance_reason.clone(),
                s.start_run_input_errors(),
                s.start_run_optional_inputs_expanded,
                effective_inputs,
            )
        };

        let preflight_matches_wf = preflight_opt
            .as_ref()
            .is_some_and(|p| p.workflow == active_wf);
        let preflight_ready = !active_wf.is_empty()
            && preflight_matches_wf
            && preflight_opt.as_ref().is_some_and(|p| p.ok);
        let can_launch = can_start
            && !preflight_loading
            && !start_submitting
            && preflight_ready
            && input_errors.is_empty();

        let declared_inputs: &[WorkflowInputView] = if preflight_matches_wf {
            preflight_opt
                .as_ref()
                .map(|p| p.inputs.as_slice())
                .unwrap_or(&[])
        } else {
            &[]
        };
        let request_inputs: Vec<&WorkflowInputView> =
            declared_inputs.iter().filter(|i| i.is_request).collect();
        let custom_inputs: Vec<&WorkflowInputView> =
            declared_inputs.iter().filter(|i| !i.is_request).collect();
        let required_custom_inputs: Vec<&WorkflowInputView> = custom_inputs
            .iter()
            .copied()
            .filter(|i| i.required && i.default.is_none())
            .collect();
        let optional_custom_inputs: Vec<&WorkflowInputView> = custom_inputs
            .iter()
            .copied()
            .filter(|i| !i.required || i.default.is_some())
            .collect();
        let request_required = request_inputs
            .iter()
            .any(|i| i.required && i.default.is_none());
        let request_desc = request_inputs
            .iter()
            .filter_map(|i| i.description.as_deref().map(str::trim))
            .find(|d| !d.is_empty());
        let error_map: BTreeMap<&str, InputCheckError> = input_errors
            .iter()
            .map(|(name, err)| (name.as_str(), *err))
            .collect();
        let optional_has_error = optional_custom_inputs
            .iter()
            .any(|i| error_map.contains_key(i.name.as_str()));
        let show_optional = optional_expanded || optional_has_error;

        let mut col = div()
            .id("factory-start-run-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(Space::Md));

        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(section_label("START WORKFLOW RUN", theme))
                .child(small_btn(
                    "start-run-recheck-btn",
                    "Recheck Preflight",
                    can_start && !preflight_loading && !start_submitting,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        let wf = this.store.read(cx).effective_start_workflow();
                        this.connection.update(cx, |c, cx| c.run_preflight(wf, cx));
                    }),
                )),
        );

        if !can_start && maintenance_reason.is_none() {
            let role_msg = if !connected_role_known && !is_read_only {
                "Connecting to daemon and checking role permissions..."
            } else {
                "Read-only role: starting workflow runs is disabled."
            };
            col = col.child(
                div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.tone_warning_bg())
                    .border_1()
                    .border_color(theme.tone_warning_fg())
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.tone_warning_fg())
                    .child(role_msg),
            );
        }

        // Workflow selector pills + custom workflow input
        let mut wf_card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.border_subtle())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(section_label("WORKFLOW", theme));

        if !workflows.is_empty() {
            wf_card = wf_card.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(Space::Xs))
                    .children(workflows.iter().map(|wf| {
                        let wf_name = wf.name.clone();
                        let selected = wf.name == active_wf;
                        div()
                            .id(SharedString::from(format!("start-wf-chip-{}", wf.name)))
                            .cursor_pointer()
                            .px(theme.space(Space::Sm))
                            .py(theme.space(Space::Xxs))
                            .rounded(theme.radius(RadiusStep::Xs))
                            .bg(if selected {
                                theme.control_selected()
                            } else {
                                theme.surface_base()
                            })
                            .border_1()
                            .border_color(if selected {
                                theme.control_selected_border()
                            } else {
                                theme.border_subtle()
                            })
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(wf.name.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.connection
                                    .update(cx, |c, cx| c.run_preflight(wf_name.clone(), cx));
                            }))
                    })),
            );
        }

        let request_heading = if request_required {
            "REQUEST *"
        } else {
            "REQUEST (OPTIONAL)"
        };
        wf_card = wf_card
            .child(self.start_workflow_input.clone())
            .child(section_label(request_heading, theme));
        if let Some(desc) = request_desc {
            wf_card = wf_card.child(
                div()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(desc.to_string())),
            );
        }
        wf_card = wf_card.child(self.start_request_input.clone());

        for inp in &required_custom_inputs {
            wf_card = wf_card.child(self.render_start_custom_input(
                &active_wf,
                inp,
                effective_inputs.get(&inp.name).map(String::as_str),
                error_map.get(inp.name.as_str()).copied(),
                can_start,
                theme,
                cx,
            ));
        }

        if !optional_custom_inputs.is_empty() {
            let opt_count = optional_custom_inputs.len();
            let toggle_label = if show_optional {
                format!("WORKFLOW INPUTS ({opt_count}) [HIDE]")
            } else {
                format!("WORKFLOW INPUTS ({opt_count}) [SHOW]")
            };
            let mut opt_section = div()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Sm))
                .pt(theme.space(Space::Xs))
                .child(
                    div()
                        .id("start-run-optional-inputs-toggle")
                        .cursor_pointer()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_body())
                        .child(SharedString::from(toggle_label))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.start_run_optional_inputs_expanded =
                                    !s.start_run_optional_inputs_expanded;
                                cx.notify();
                            });
                        })),
                );
            if show_optional {
                for inp in &optional_custom_inputs {
                    opt_section = opt_section.child(self.render_start_custom_input(
                        &active_wf,
                        inp,
                        effective_inputs.get(&inp.name).map(String::as_str),
                        error_map.get(inp.name.as_str()).copied(),
                        can_start,
                        theme,
                        cx,
                    ));
                }
            }
            wf_card = wf_card.child(opt_section);
        }

        let launch_caption = if start_submitting {
            "Starting workflow run...".to_string()
        } else if preflight_loading {
            "Checking workflow readiness...".to_string()
        } else if preflight_ready && !input_errors.is_empty() {
            let names: Vec<&str> = input_errors.iter().map(|(n, _)| n.as_str()).collect();
            let has_missing = input_errors
                .iter()
                .any(|(_, e)| matches!(e, InputCheckError::MissingRequired));
            if has_missing {
                format!(
                    "Complete required inputs before launching: {}",
                    names.join(", ")
                )
            } else {
                format!("Fix invalid inputs before launching: {}", names.join(", "))
            }
        } else if preflight_ready {
            "Preflight passed; ready to launch.".to_string()
        } else if preflight_opt.is_none() {
            "Press Enter or click Recheck Preflight to check readiness.".to_string()
        } else if !preflight_matches_wf {
            "Press Enter or click Recheck Preflight to validate this workflow.".to_string()
        } else {
            "Resolve preflight blockers below before launching.".to_string()
        };

        wf_card = wf_card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .pt(theme.space(Space::Xs))
                .child(
                    div()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(launch_caption)),
                )
                .child(primary_btn(
                    "start-run-submit-btn",
                    if start_submitting {
                        "Starting Run..."
                    } else {
                        "Start Run"
                    },
                    can_launch,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.trigger_start_run(cx);
                    }),
                )),
        );
        col = col.child(wf_card);

        // Defensive raced `run.start` error banner with typed remediation CTA
        if let Some(err) = start_err {
            col = col.child(self.render_raced_start_error(
                &err,
                is_admin,
                init_submitting,
                theme,
                cx,
            ));
        }

        // Preflight status / structured blockers & inline remediations
        if preflight_loading {
            col = col.child(
                div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("Running repository and workflow preflight check..."),
            );
        } else if let Some(report) = preflight_opt {
            if !preflight_matches_wf {
                col = col.child(
                    div()
                        .p(theme.space(Space::Md))
                        .rounded(theme.radius(RadiusStep::Sm))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_muted())
                        .child("Workflow selection changed; press Enter or click Recheck Preflight to validate."),
                );
            } else if report.ok {
                let mut ok_card = div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.tone_success_bg())
                    .border_1()
                    .border_color(theme.tone_success_fg())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.tone_success_fg())
                            .child(SharedString::from(format!(
                                "Preflight ready for `{}` (base {})",
                                report.workflow,
                                if report.base_sha.is_empty() {
                                    "HEAD"
                                } else {
                                    report.base_sha.as_str()
                                }
                            ))),
                    );
                for warn in &report.warnings {
                    ok_card = ok_card.child(
                        div()
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.tone_warning_fg())
                            .child(SharedString::from(format!("Warning: {warn}"))),
                    );
                }
                col = col.child(ok_card);
            } else {
                let mut issues_col = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Sm))
                    .child(section_label("PREFLIGHT BLOCKERS", theme));

                if report.issues.is_empty() {
                    for err_line in &report.errors {
                        issues_col = issues_col.child(
                            div()
                                .p(theme.space(Space::Md))
                                .rounded(theme.radius(RadiusStep::Sm))
                                .bg(theme.tone_danger_bg())
                                .border_1()
                                .border_color(theme.tone_danger_fg())
                                .text_size(theme.scaled(12.0))
                                .text_color(theme.tone_danger_fg())
                                .child(SharedString::from(err_line.clone())),
                        );
                    }
                } else {
                    let mut rendered_init_preview = false;
                    for (idx, issue) in report.issues.iter().enumerate() {
                        let is_init_issue =
                            matches!(issue.remediation, Some(RemediationAction::InitProject))
                                || matches!(issue.kind, PreflightIssueKind::ProjectNotInitialized);
                        let expand_init_box = is_init_issue && !rendered_init_preview;
                        if expand_init_box {
                            rendered_init_preview = true;
                        }
                        issues_col = issues_col.child(self.render_preflight_issue_card(
                            idx,
                            issue,
                            is_admin,
                            expand_init_box,
                            init_preview.as_ref(),
                            init_preview_loading,
                            init_submitting,
                            init_show_yaml,
                            theme,
                            cx,
                        ));
                    }
                }
                col = col.child(issues_col);
            }
        }

        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_start_custom_input(
        &self,
        active_wf: &str,
        inp: &WorkflowInputView,
        effective_value: Option<&str>,
        error: Option<InputCheckError>,
        can_start: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_req = inp.required && inp.default.is_none();
        let label = if is_req {
            format!("{} *", inp.name.to_uppercase())
        } else {
            inp.name.to_uppercase()
        };
        let mut field = div()
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xxs))
            .child(section_label(&label, theme));

        if let Some(desc) = inp
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            field = field.child(
                div()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(desc.to_string())),
            );
        }

        match inp.kind {
            WorkflowInputKind::Bool => {
                let current = effective_value.map(str::trim);
                field = field.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(theme.space(Space::Xs))
                        .children(["true", "false"].into_iter().map(|opt| {
                            let selected = current == Some(opt);
                            let name_click = inp.name.clone();
                            let val_click = opt.to_string();
                            let chip = div()
                                .id(SharedString::from(format!(
                                    "start-input-bool-{}-{opt}",
                                    inp.name
                                )))
                                .px(theme.space(Space::Sm))
                                .py(theme.space(Space::Xxs))
                                .rounded(theme.radius(RadiusStep::Xs))
                                .bg(if selected {
                                    theme.control_selected()
                                } else {
                                    theme.surface_base()
                                })
                                .border_1()
                                .border_color(if selected {
                                    theme.control_selected_border()
                                } else {
                                    theme.border_subtle()
                                })
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(TypeRole::Caption))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(opt));
                            if can_start {
                                chip.cursor_pointer().on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            s.start_run_inputs
                                                .insert(name_click.clone(), val_click.clone());
                                            cx.notify();
                                        });
                                    },
                                ))
                            } else {
                                chip
                            }
                        })),
                );
            }
            WorkflowInputKind::Enum => {
                let current = effective_value.map(str::trim);
                field = field.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(theme.space(Space::Xs))
                        .children(inp.values.iter().map(|opt| {
                            let selected = current == Some(opt.as_str());
                            let name_click = inp.name.clone();
                            let val_click = opt.clone();
                            let chip = div()
                                .id(SharedString::from(format!(
                                    "start-input-enum-{}-{opt}",
                                    inp.name
                                )))
                                .px(theme.space(Space::Sm))
                                .py(theme.space(Space::Xxs))
                                .rounded(theme.radius(RadiusStep::Xs))
                                .bg(if selected {
                                    theme.control_selected()
                                } else {
                                    theme.surface_base()
                                })
                                .border_1()
                                .border_color(if selected {
                                    theme.control_selected_border()
                                } else {
                                    theme.border_subtle()
                                })
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(TypeRole::Caption))
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(opt.clone()));
                            if can_start {
                                chip.cursor_pointer().on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            s.start_run_inputs
                                                .insert(name_click.clone(), val_click.clone());
                                            cx.notify();
                                        });
                                    },
                                ))
                            } else {
                                chip
                            }
                        })),
                );
            }
            WorkflowInputKind::Text
            | WorkflowInputKind::Int
            | WorkflowInputKind::Document { .. } => {
                if let Some(entity) = self
                    .start_input_entities
                    .get(&(active_wf.to_string(), inp.name.clone()))
                {
                    field = field.child(entity.clone());
                }
            }
        }

        if let Some(InputCheckError::InvalidValue(expected)) = error {
            field = field.child(
                div()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.tone_danger_fg())
                    .child(SharedString::from(format!("Expected {expected}."))),
            );
        }

        field.into_any_element()
    }

    fn render_raced_start_error(
        &self,
        err: &yunta_protocol::error::ProtocolError,
        is_admin: bool,
        init_submitting: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut banner = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.tone_danger_bg())
            .border_1()
            .border_color(theme.tone_danger_fg())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme.space(Space::Md))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xxs))
                    .child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.tone_danger_fg())
                            .child("Run start blocked"),
                    )
                    .child(
                        div()
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.tone_danger_fg())
                            .child(SharedString::from(err.to_string())),
                    ),
            );

        match err.rule.as_deref() {
            Some("project_not_initialized") => {
                if is_admin {
                    banner = banner.child(primary_btn(
                        "start-raced-init-btn",
                        if init_submitting {
                            "Initializing..."
                        } else {
                            "Initialize Project"
                        },
                        !init_submitting,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.init_project(false, cx));
                        }),
                    ));
                } else {
                    banner = banner.child(small_btn(
                        "start-raced-view-settings-btn",
                        "View Project Settings",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.jump_to_settings_scope(ConfigScope::Project, cx);
                        }),
                    ));
                }
            }
            Some("config_invalid") => {
                let target_scope = err
                    .data
                    .get("scope")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_config_scope)
                    .unwrap_or(ConfigScope::Project);
                let label = match target_scope {
                    ConfigScope::Person => "Open Person Settings",
                    ConfigScope::Organization => "View Organization Policy",
                    ConfigScope::Project => "Open Project Settings",
                };
                banner = banner.child(small_btn(
                    "start-raced-edit-settings-btn",
                    label,
                    true,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.jump_to_settings_scope(target_scope, cx);
                    }),
                ));
            }
            Some("migration_required") => {
                banner = banner.child(small_btn(
                    "start-raced-migrations-btn",
                    "Open Migrations",
                    true,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.jump_to_factory_section(FactorySection::Migrations, cx);
                    }),
                ));
            }
            _ => {}
        }
        banner
    }

    #[allow(clippy::too_many_arguments)]
    fn render_preflight_issue_card(
        &self,
        idx: usize,
        issue: &PreflightIssue,
        is_admin: bool,
        expand_init_box: bool,
        init_preview: Option<&ProjectInitView>,
        init_preview_loading: bool,
        init_submitting: bool,
        init_show_yaml: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(theme.tone_warning_fg())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm));

        let heading = match &issue.kind {
            PreflightIssueKind::ProjectNotInitialized => {
                "Project configuration missing".to_string()
            }
            PreflightIssueKind::ConfigInvalid {
                scope,
                path,
                line,
                column,
            } => {
                let loc = match (line, column) {
                    (Some(l), Some(c)) => format!("{path}:{l}:{c}"),
                    (Some(l), None) => format!("{path}:{l}"),
                    _ => path.clone(),
                };
                format!("Invalid {scope} configuration ({loc})")
            }
            PreflightIssueKind::MissingRunners { runners } => {
                format!("Missing runners: {}", runners.join(", "))
            }
            PreflightIssueKind::MissingCommands { commands } => {
                format!("Missing commands: {}", commands.join(", "))
            }
            PreflightIssueKind::Provider { provider, .. } => {
                format!("Provider `{provider}` cannot launch")
            }
            PreflightIssueKind::WorkflowNotFound { workflow } => {
                format!("Workflow not found: {workflow}")
            }
            PreflightIssueKind::WorkflowInvalid { rule } => {
                format!("Workflow check failed ({rule})")
            }
            PreflightIssueKind::InputInvalid { input, rule } => {
                format!("Input `{input}` invalid ({rule})")
            }
            PreflightIssueKind::PolicyDenied { rule } => {
                format!("Denied by organization policy ({rule})")
            }
            PreflightIssueKind::ParallelRunsCap { active, limit } => {
                format!("Parallel run limit reached ({active} of {limit})")
            }
            PreflightIssueKind::BaseRefInvalid => "Invalid base git reference".to_string(),
            PreflightIssueKind::MaintenanceRequired => "Daemon maintenance required".to_string(),
            PreflightIssueKind::GatewayUnavailable { provider } => {
                format!("Gateway unavailable for `{provider}`")
            }
        };

        card = card
            .child(
                div()
                    .text_size(theme.scaled(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.tone_warning_fg())
                    .child(SharedString::from(heading)),
            )
            .child(
                div()
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(issue.message.clone())),
            );

        if !issue.fix.trim().is_empty() {
            card = card.child(
                div()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(issue.fix.clone())),
            );
        }

        let effective_remediation = issue.remediation.clone().or(match &issue.kind {
            PreflightIssueKind::ProjectNotInitialized => Some(RemediationAction::InitProject),
            PreflightIssueKind::MaintenanceRequired => Some(RemediationAction::RunMigrate),
            PreflightIssueKind::Provider { .. } | PreflightIssueKind::GatewayUnavailable { .. } => {
                Some(RemediationAction::CheckProviders)
            }
            _ => None,
        });

        match effective_remediation {
            Some(RemediationAction::InitProject) => {
                if !expand_init_box {
                    // The primary initialization preview card is already expanded above.
                } else if is_admin {
                    card = card.child(self.render_inline_init_preview_box(
                        &format!("start-init-{idx}"),
                        "Initialize Project",
                        init_preview,
                        init_preview_loading,
                        init_submitting,
                        init_show_yaml,
                        theme,
                        cx,
                    ));
                } else {
                    card = card.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme.space(Space::Sm))
                            .p(theme.space(Space::Sm))
                            .rounded(theme.radius(RadiusStep::Xs))
                            .bg(theme.surface_base())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child("Ask a project Admin to initialize .yunta/config.yaml."),
                            )
                            .child(small_btn(
                                &format!("preflight-view-settings-{idx}"),
                                "View Project Settings",
                                true,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.jump_to_settings_scope(ConfigScope::Project, cx);
                                }),
                            )),
                    );
                }
            }
            Some(RemediationAction::EditConfig { scope }) => {
                if let Some(target_scope) = parse_config_scope(&scope) {
                    let btn_label = match target_scope {
                        ConfigScope::Person => "Open Person Settings",
                        ConfigScope::Organization => "View Organization Policy",
                        ConfigScope::Project => "Open Project Settings",
                    };
                    card = card.child(div().flex().flex_row().child(small_btn(
                        &format!("preflight-edit-config-{idx}"),
                        btn_label,
                        true,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.jump_to_settings_scope(target_scope, cx);
                        }),
                    )));
                }
            }
            Some(RemediationAction::RunMigrate) => {
                card = card.child(div().flex().flex_row().child(primary_btn(
                    &format!("preflight-open-migrations-{idx}"),
                    "Open Migrations",
                    true,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.jump_to_factory_section(FactorySection::Migrations, cx);
                    }),
                )));
            }
            Some(RemediationAction::CheckProviders) => {
                card = card.child(div().flex().flex_row().child(small_btn(
                    &format!("preflight-check-providers-{idx}"),
                    "Open Providers",
                    true,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        this.jump_to_factory_section(FactorySection::Providers, cx);
                    }),
                )));
            }
            Some(RemediationAction::InspectWorkflow { workflow })
                if !workflow.trim().is_empty()
                    && !matches!(issue.kind, PreflightIssueKind::InputInvalid { .. }) =>
            {
                card = card.child(div().flex().flex_row().child(small_btn(
                    &format!("preflight-inspect-wf-{idx}"),
                    "Inspect Workflow",
                    true,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        let wf = workflow.clone();
                        let needs_load = !this.store.read(cx).workflow_editors.contains_key(&wf);
                        this.store.update(cx, |s, cx| {
                            s.open_workflow_tab(wf.clone());
                            cx.notify();
                        });
                        if needs_load {
                            this.connection
                                .update(cx, |c, cx| c.load_workflow_source(wf, cx));
                        }
                    }),
                )));
            }
            Some(RemediationAction::InspectWorkflow { .. }) | None => {}
        }

        card
    }

    #[allow(clippy::too_many_arguments)]
    fn render_inline_init_preview_box(
        &self,
        id_prefix: &str,
        cta_label: &str,
        init_preview: Option<&ProjectInitView>,
        init_preview_loading: bool,
        init_submitting: bool,
        init_show_yaml: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut box_div = div()
            .p(theme.space(Space::Sm))
            .rounded(theme.radius(RadiusStep::Xs))
            .bg(theme.surface_base())
            .border_1()
            .border_color(theme.border_subtle())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xs));

        if init_preview_loading {
            box_div = box_div.child(
                div()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child("Detecting local provider CLIs and test commands..."),
            );
        } else if let Some(preview) = init_preview {
            let providers_text = if preview.detected_providers.is_empty() {
                "none detected".to_string()
            } else {
                preview.detected_providers.join(", ")
            };
            box_div = box_div
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(format!(
                            "Detected providers: {providers_text} | primary: {}",
                            preview.primary_provider
                        ))),
                )
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "Test command: {}",
                            preview.test_command
                        ))),
                );

            if init_show_yaml {
                let highlighted =
                    highlight_lines_for_language(LanguageId::Yaml, &preview.config_yaml);
                let total_lines = highlighted.len();
                let omitted = total_lines.saturating_sub(MAX_MIGRATION_CARD_PREVIEW_LINES);
                let mut yaml_col = div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_subtle())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .flex()
                    .flex_col();
                for spans in highlighted
                    .into_iter()
                    .take(MAX_MIGRATION_CARD_PREVIEW_LINES)
                {
                    let mut line_runs = div().flex().flex_row();
                    for sp in spans {
                        let col = sp
                            .role
                            .map(|r| theme.syntax_color(r))
                            .unwrap_or_else(|| theme.ink_body());
                        line_runs = line_runs
                            .child(div().text_color(col).child(SharedString::from(sp.text)));
                    }
                    yaml_col = yaml_col.child(line_runs);
                }
                if omitted > 0 {
                    let noun = if omitted == 1 { "line" } else { "lines" };
                    yaml_col = yaml_col.child(
                        div()
                            .pt(theme.space(Space::Xxs))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!(
                                "... {omitted} more {noun} omitted"
                            ))),
                    );
                }
                box_div = box_div.child(yaml_col);
            }
        }

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(Space::Sm))
            .child(primary_btn(
                &format!("{id_prefix}-apply-btn"),
                if init_submitting {
                    "Initializing..."
                } else {
                    cta_label
                },
                !init_submitting,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.init_project(false, cx));
                }),
            ));

        if init_preview.is_some() {
            actions = actions.child(small_btn(
                &format!("{id_prefix}-toggle-yaml-btn"),
                if init_show_yaml {
                    "Hide Config YAML"
                } else {
                    "Preview Config YAML"
                },
                true,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |s, cx| {
                        s.init_show_yaml = !s.init_show_yaml;
                        cx.notify();
                    });
                }),
            ));
        } else if !init_preview_loading {
            actions = actions.child(small_btn(
                &format!("{id_prefix}-load-preview-btn"),
                "Preview Starter Config",
                true,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.preview_project_init(cx));
                }),
            ));
        }

        box_div.child(actions)
    }

    fn jump_to_settings_scope(&self, scope: ConfigScope, cx: &mut Context<Self>) {
        let (in_maintenance, should_load_scope) = {
            let s = self.store.read(cx);
            let maint = s.maintenance_reason.is_some();
            let load = !maint && s.config_editors.get(&scope).is_none_or(|ed| !ed.is_dirty());
            (maint, load)
        };
        self.store.update(cx, |s, cx| {
            s.active_settings_scope = scope;
            s.open_factory_tab(FactorySection::Settings);
            cx.notify();
        });
        self.connection.update(cx, |c, cx| {
            if should_load_scope {
                c.load_config_scope(scope, cx);
            }
            if !in_maintenance {
                c.load_migration_plan(cx);
            }
        });
    }

    fn jump_to_factory_section(&self, section: FactorySection, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.open_factory_tab(section);
            cx.notify();
        });
        self.connection
            .update(cx, |c, cx| c.hydrate_factory_section(section, cx));
    }

    fn render_header(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let cur = self.active_section;
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(theme.scaled(FACTORY_HEADER_PX))
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .children(FactorySection::ALL.into_iter().map(|sec| {
                        let active = sec == cur;
                        let slug = sec.label().to_ascii_lowercase().replace(' ', "-");
                        div()
                            .id(SharedString::from(format!("factory-nav-{slug}")))
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if active {
                                theme.control_selected()
                            } else {
                                gpui::transparent_black()
                            })
                            .hover(|st| st.bg(theme.control_highlight()))
                            .text_size(theme.scaled(12.0))
                            .font_weight(if active {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(if active {
                                theme.ink_primary()
                            } else {
                                theme.ink_muted()
                            })
                            .child(SharedString::from(format!(
                                "{} {}",
                                sec.glyph(),
                                sec.label()
                            )))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| {
                                    s.open_factory_tab(sec);
                                    cx.notify();
                                });
                                this.connection
                                    .update(cx, |c, cx| c.hydrate_factory_section(sec, cx));
                            }))
                    })),
            )
            .child(small_btn(
                "factory-refresh-btn",
                "Refresh",
                true,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.hydrate_factory_section(cur, cx));
                }),
            ))
            .into_any_element()
    }

    fn render_work(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (subtab, status_filter, runs, merge_queue, initiatives, is_readonly) = {
            let s = self.store.read(cx);
            (
                s.work_subtab,
                s.work_status_filter,
                s.runs.clone(),
                s.merge_queue.clone(),
                s.initiatives.clone(),
                s.is_read_only(),
            )
        };

        let subtab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .children(
                [
                    (WorkSubtab::Runs, "runs", format!("Runs ({})", runs.len())),
                    (
                        WorkSubtab::MergeQueue,
                        "merge-queue",
                        format!(
                            "Merge Queue ({})",
                            merge_queue.as_ref().map_or(0, |m| m.items.len())
                        ),
                    ),
                    (
                        WorkSubtab::Initiatives,
                        "initiatives",
                        format!("Initiatives ({})", initiatives.len()),
                    ),
                ]
                .into_iter()
                .map(|(tab, slug, label)| {
                    let active = tab == subtab;
                    div()
                        .id(SharedString::from(format!("work-subtab-{slug}")))
                        .cursor_pointer()
                        .px(theme.space(surco_tokens::Space::Sm))
                        .py(theme.space(surco_tokens::Space::Xs))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .bg(if active {
                            theme.control_selected()
                        } else {
                            theme.surface_subtle()
                        })
                        .border_1()
                        .border_color(if active {
                            theme.control_selected_border()
                        } else {
                            theme.border_subtle()
                        })
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.disarm_destructive();
                            this.store.update(cx, |s, cx| {
                                s.work_subtab = tab;
                                cx.notify();
                            });
                        }))
                }),
            );

        let content: gpui::AnyElement = match subtab {
            WorkSubtab::Runs => {
                let filters: [(Option<RunStatus>, &str); 5] = [
                    (None, "All"),
                    (Some(RunStatus::Waiting), "Waiting"),
                    (Some(RunStatus::Running), "Running"),
                    (Some(RunStatus::Stopped), "Stopped"),
                    (Some(RunStatus::Finished), "Finished"),
                ];
                let filter_bar = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .pb(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .children(filters.into_iter().map(|(st_opt, lbl)| {
                                let active = status_filter == st_opt;
                                div()
                                    .id(SharedString::from(format!("work-filter-{lbl}")))
                                    .cursor_pointer()
                                    .px(theme.space(surco_tokens::Space::Sm))
                                    .py(theme.space(surco_tokens::Space::Xxs))
                                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                    .bg(if active {
                                        theme.control_selected()
                                    } else {
                                        theme.surface_subtle()
                                    })
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(if active {
                                        theme.ink_primary()
                                    } else {
                                        theme.ink_muted()
                                    })
                                    .child(lbl)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |s, cx| {
                                            s.work_status_filter = st_opt;
                                            cx.notify();
                                        });
                                    }))
                            })),
                    )
                    .child(primary_btn(
                        "work-open-start-run-btn",
                        "Start Run",
                        !is_readonly,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.jump_to_factory_section(FactorySection::StartRun, cx);
                        }),
                    ));

                let filtered: Vec<_> = runs
                    .into_iter()
                    .filter(|r| status_filter.is_none_or(|f| r.status == f))
                    .collect();

                let mut rows = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(filter_bar);
                if filtered.is_empty() {
                    rows = rows.child(
                        div()
                            .py(theme.space(surco_tokens::Space::Lg))
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_muted())
                            .child("No runs match the active status filter."),
                    );
                } else {
                    for run in filtered {
                        let rid_open = run.id.as_str().to_string();
                        let rid_stop = run.id.clone();
                        let rid_resume = run.id.clone();
                        let rid_delete = run.id.clone();
                        let status_col = match run.status {
                            RunStatus::Waiting => theme.tone_warning_fg(),
                            RunStatus::Running => theme.tone_info_fg(),
                            RunStatus::Finished => theme.tone_success_fg(),
                            _ => theme.ink_muted(),
                        };
                        let title = run
                            .request
                            .clone()
                            .unwrap_or_else(|| format!("{} run", run.workflow));
                        let branch = run.branch.clone().unwrap_or_else(|| "detached".to_string());
                        let is_running_or_waiting =
                            matches!(run.status, RunStatus::Running | RunStatus::Waiting);
                        let is_stopped = run.status == RunStatus::Stopped;
                        let is_deletable = matches!(
                            run.status,
                            RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed
                        );

                        rows = rows.child(
                            div()
                                .id(SharedString::from(format!("work-run-{}", run.id)))
                                .cursor_pointer()
                                .p(theme.space(surco_tokens::Space::Md))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                                .bg(theme.surface_raised())
                                .border_1()
                                .border_color(theme.border_subtle())
                                .hover(|st| st.bg(theme.control_highlight()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(theme.space(surco_tokens::Space::Md))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.switch_session(&rid_open);
                                        cx.notify();
                                    });
                                    this.connection
                                        .update(cx, |c, cx| c.sync_active_session_data(cx));
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.space(surco_tokens::Space::Xxs))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(theme.space(surco_tokens::Space::Sm))
                                                .child(
                                                    div()
                                                        .text_color(status_col)
                                                        .text_size(theme.type_px(
                                                            surco_tokens::TypeRole::Caption,
                                                        ))
                                                        .child(run_status_glyph(run.status)),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(mono_font_family())
                                                        .text_size(theme.type_px(
                                                            surco_tokens::TypeRole::Caption,
                                                        ))
                                                        .text_color(theme.ink_muted())
                                                        .child(SharedString::from(format!(
                                                            "r/{} | {}",
                                                            run.id.short_id(),
                                                            run.workflow
                                                        ))),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(theme.scaled(12.5))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.ink_primary())
                                                        .child(SharedString::from(title)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(theme.ink_muted())
                                                .child(SharedString::from(format!(
                                                    "{} | branch {} | {}",
                                                    format_run_status(run.status),
                                                    branch,
                                                    crate::workspace::format_run_progress(&run)
                                                ))),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(theme.space(surco_tokens::Space::Xs))
                                        .when(is_running_or_waiting, |r| {
                                            let action =
                                                PendingDestructiveAction::StopRun(rid_stop.clone());
                                            if let Some(unlocked) = self.armed_state_for(&action) {
                                                let action_confirm = action.clone();
                                                r.child(small_btn(
                                                    &format!("work-stop-cancel-{}", run.id),
                                                    "Cancel",
                                                    true,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.disarm_destructive();
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(small_btn(
                                                    &format!("work-stop-confirm-{}", run.id),
                                                    if unlocked {
                                                        "Confirm Stop"
                                                    } else {
                                                        "Wait 0.4s..."
                                                    },
                                                    !is_readonly && unlocked,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.try_confirm_destructive(
                                                            &action_confirm,
                                                            Instant::now(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            } else {
                                                let action_arm = action;
                                                r.child(small_btn(
                                                    &format!("work-stop-{}", run.id),
                                                    "Stop",
                                                    !is_readonly,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.arm_destructive(
                                                            action_arm.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            }
                                        })
                                        .when(is_stopped, |r| {
                                            r.child(small_btn(
                                                &format!("work-resume-{}", run.id),
                                                "Resume",
                                                !is_readonly,
                                                theme,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.connection.update(cx, |c, cx| {
                                                        c.run_lifecycle_action(
                                                            Method::RunResume,
                                                            rid_resume.clone(),
                                                            cx,
                                                        )
                                                    });
                                                }),
                                            ))
                                        })
                                        .when(is_deletable, |r| {
                                            let action = PendingDestructiveAction::DeleteRun(
                                                rid_delete.clone(),
                                            );
                                            if let Some(unlocked) = self.armed_state_for(&action) {
                                                let action_confirm = action.clone();
                                                r.child(small_btn(
                                                    &format!("work-delete-cancel-{}", run.id),
                                                    "Cancel",
                                                    true,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.disarm_destructive();
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(small_btn(
                                                    &format!("work-delete-confirm-{}", run.id),
                                                    if unlocked {
                                                        "Confirm Delete"
                                                    } else {
                                                        "Wait 0.4s..."
                                                    },
                                                    !is_readonly && unlocked,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.try_confirm_destructive(
                                                            &action_confirm,
                                                            Instant::now(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            } else {
                                                let action_arm = action;
                                                r.child(small_btn(
                                                    &format!("work-delete-{}", run.id),
                                                    "Delete",
                                                    !is_readonly,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.arm_destructive(
                                                            action_arm.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            }
                                        }),
                                ),
                        );
                    }
                }
                rows.into_any_element()
            }
            WorkSubtab::MergeQueue => {
                let mut mq_col = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Sm));
                if let Some(mq) = merge_queue {
                    let mode_label = match mq.mode {
                        MergeQueueMode::PrApiStrict => "PR API Strict",
                        MergeQueueMode::External => "External Queue",
                        MergeQueueMode::ManualPrMerge => "Manual PR Merge",
                    };
                    mq_col = mq_col.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(12.0))
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "Merge Queue Mode: {mode_label}{}",
                                        if mq.paused { " (PAUSED)" } else { "" }
                                    ))),
                            ),
                    );
                    if mq.items.is_empty() {
                        mq_col = mq_col.child(
                            div()
                                .text_size(theme.scaled(12.5))
                                .text_color(theme.ink_muted())
                                .child("No pull requests currently queued."),
                        );
                    }
                    for item in mq.items {
                        let id_pause = item.item_id.clone();
                        let id_resume = item.item_id.clone();
                        let id_evict = item.item_id.clone();
                        let state_str = format_mq_state(item.state);
                        mq_col = mq_col.child(
                            div()
                                .p(theme.space(surco_tokens::Space::Md))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                                .bg(theme.surface_raised())
                                .border_1()
                                .border_color(theme.border_subtle())
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(theme.space(surco_tokens::Space::Xxs))
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(theme.scaled(12.0))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.ink_primary())
                                                .child(SharedString::from(format!(
                                                    "PR #{} | {} -> {} | {}",
                                                    item.pr_number,
                                                    item.branch_name,
                                                    item.target_branch,
                                                    state_str
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .font_family(mono_font_family())
                                                .text_size(
                                                    theme.type_px(surco_tokens::TypeRole::Caption),
                                                )
                                                .text_color(theme.ink_muted())
                                                .child(SharedString::from(format!(
                                                    "project {} | repairs: {}{}",
                                                    item.project_id,
                                                    item.repair_count,
                                                    if item.requires_human_reapproval {
                                                        " | human reapproval required"
                                                    } else {
                                                        ""
                                                    }
                                                ))),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(theme.space(surco_tokens::Space::Xs))
                                        .child(small_btn(
                                            &format!("mq-pause-{}", item.item_id),
                                            "Pause",
                                            !is_readonly,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                this.connection.update(cx, |c, cx| {
                                                    c.merge_queue_action(
                                                        Method::MergeQueuePause,
                                                        id_pause.clone(),
                                                        cx,
                                                    )
                                                });
                                            }),
                                        ))
                                        .child(small_btn(
                                            &format!("mq-resume-{}", item.item_id),
                                            "Resume",
                                            !is_readonly,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                this.connection.update(cx, |c, cx| {
                                                    c.merge_queue_action(
                                                        Method::MergeQueueResume,
                                                        id_resume.clone(),
                                                        cx,
                                                    )
                                                });
                                            }),
                                        ))
                                        .when(
                                            self.armed_state_for(
                                                &PendingDestructiveAction::EvictQueueItem(
                                                    id_evict.clone(),
                                                ),
                                            )
                                            .is_none(),
                                            |row| {
                                                let action_arm =
                                                    PendingDestructiveAction::EvictQueueItem(
                                                        id_evict.clone(),
                                                    );
                                                row.child(small_btn(
                                                    &format!("mq-evict-{}", item.item_id),
                                                    "Evict",
                                                    !is_readonly,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.arm_destructive(
                                                            action_arm.clone(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            },
                                        )
                                        .when_some(
                                            self.armed_state_for(
                                                &PendingDestructiveAction::EvictQueueItem(
                                                    id_evict.clone(),
                                                ),
                                            ),
                                            |row, unlocked| {
                                                let action_confirm =
                                                    PendingDestructiveAction::EvictQueueItem(
                                                        id_evict.clone(),
                                                    );
                                                row.child(small_btn(
                                                    &format!("mq-evict-cancel-{}", item.item_id),
                                                    "Cancel",
                                                    true,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.disarm_destructive();
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(small_btn(
                                                    &format!("mq-evict-confirm-{}", item.item_id),
                                                    if unlocked {
                                                        "Confirm Evict"
                                                    } else {
                                                        "Wait 0.4s..."
                                                    },
                                                    !is_readonly && unlocked,
                                                    theme,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.try_confirm_destructive(
                                                            &action_confirm,
                                                            Instant::now(),
                                                            cx,
                                                        );
                                                    }),
                                                ))
                                            },
                                        ),
                                ),
                        );
                    }
                } else {
                    mq_col = mq_col.child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_muted())
                            .child("Merge queue telemetry has not loaded yet."),
                    );
                }
                mq_col.into_any_element()
            }
            WorkSubtab::Initiatives => {
                let mut init_col = div()
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Md));
                if initiatives.is_empty() {
                    init_col = init_col.child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.ink_muted())
                            .child("No multi-repository initiatives active."),
                    );
                }
                for init in initiatives {
                    let id_resume = init.id.clone();
                    let id_abort = init.id.clone();
                    let state_str = format_initiative_state(init.state);
                    init_col = init_col.child(
                        div()
                            .p(theme.space(surco_tokens::Space::Md))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                            .bg(theme.surface_raised())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(theme.space(surco_tokens::Space::Xxs))
                                            .child(
                                                div()
                                                    .font_family(mono_font_family())
                                                    .text_size(theme.scaled(12.5))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.ink_primary())
                                                    .child(SharedString::from(format!(
                                                        "{} [{}]",
                                                        init.id, state_str
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .text_size(theme.scaled(12.0))
                                                    .text_color(theme.ink_body())
                                                    .child(SharedString::from(init.description)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap(theme.space(surco_tokens::Space::Xs))
                                            .child(small_btn(
                                                &format!("init-resume-{}", init.id),
                                                "Resume",
                                                !is_readonly,
                                                theme,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.connection.update(cx, |c, cx| {
                                                        c.initiative_action(
                                                            Method::InitiativeResume,
                                                            id_resume.clone(),
                                                            cx,
                                                        )
                                                    });
                                                }),
                                            ))
                                            .when(
                                                self.armed_state_for(
                                                    &PendingDestructiveAction::AbortInitiative(
                                                        id_abort.clone(),
                                                    ),
                                                )
                                                .is_none(),
                                                |row| {
                                                    let action_arm =
                                                        PendingDestructiveAction::AbortInitiative(
                                                            id_abort.clone(),
                                                        );
                                                    row.child(small_btn(
                                                        &format!("init-abort-{}", init.id),
                                                        "Abort",
                                                        !is_readonly,
                                                        theme,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.arm_destructive(
                                                                action_arm.clone(),
                                                                cx,
                                                            );
                                                        }),
                                                    ))
                                                },
                                            )
                                            .when_some(
                                                self.armed_state_for(
                                                    &PendingDestructiveAction::AbortInitiative(
                                                        id_abort.clone(),
                                                    ),
                                                ),
                                                |row, unlocked| {
                                                    let action_confirm =
                                                        PendingDestructiveAction::AbortInitiative(
                                                            id_abort.clone(),
                                                        );
                                                    row.child(small_btn(
                                                        &format!("init-abort-cancel-{}", init.id),
                                                        "Cancel",
                                                        true,
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.disarm_destructive();
                                                            cx.notify();
                                                        }),
                                                    ))
                                                    .child(small_btn(
                                                        &format!("init-abort-confirm-{}", init.id),
                                                        if unlocked {
                                                            "Confirm Abort"
                                                        } else {
                                                            "Wait 0.4s..."
                                                        },
                                                        !is_readonly && unlocked,
                                                        theme,
                                                        cx.listener(move |this, _, _, cx| {
                                                            this.try_confirm_destructive(
                                                                &action_confirm,
                                                                Instant::now(),
                                                                cx,
                                                            );
                                                        }),
                                                    ))
                                                },
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(theme.space(surco_tokens::Space::Sm))
                                    .children(init.stages.into_iter().map(|st| {
                                        let st_col = match st.status {
                                            InitiativeStageStatus::Succeeded => {
                                                theme.tone_success_fg()
                                            }
                                            InitiativeStageStatus::Running => theme.tone_info_fg(),
                                            InitiativeStageStatus::Failed
                                            | InitiativeStageStatus::MergedNeedsCompensation => {
                                                theme.tone_danger_fg()
                                            }
                                            InitiativeStageStatus::Pending
                                            | InitiativeStageStatus::NoChanges
                                            | InitiativeStageStatus::Skipped => theme.ink_muted(),
                                        };
                                        let run_jump = st.run_id.clone();
                                        let mut chip = div()
                                            .id(SharedString::from(format!(
                                                "init-stage-{}-{}",
                                                init.id, st.id
                                            )))
                                            .px(theme.space(surco_tokens::Space::Sm))
                                            .py(theme.space(surco_tokens::Space::Xs))
                                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                            .bg(theme.surface_base())
                                            .border_1()
                                            .border_color(theme.border_subtle())
                                            .font_family(mono_font_family())
                                            .text_size(
                                                theme.type_px(surco_tokens::TypeRole::Caption),
                                            )
                                            .text_color(st_col)
                                            .child(SharedString::from(format!(
                                                "{} ({}) : {}",
                                                st.id,
                                                st.project_id,
                                                format_stage_status(st.status)
                                            )));
                                        if let Some(rid) = run_jump {
                                            chip = chip.cursor_pointer().on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    this.store.update(cx, |s, cx| {
                                                        s.switch_session(&rid);
                                                        cx.notify();
                                                    });
                                                    this.connection.update(cx, |c, cx| {
                                                        c.sync_active_session_data(cx)
                                                    });
                                                },
                                            ));
                                        }
                                        chip
                                    })),
                            ),
                    );
                }
                init_col.into_any_element()
            }
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(subtab_bar)
            .child(
                div()
                    .id("factory-work-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p(theme.space(surco_tokens::Space::Lg))
                    .child(content),
            )
            .into_any_element()
    }

    fn render_health(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (summary_opt, table_mode, policy_off_msg) = {
            let s = self.store.read(cx);
            let policy_msg = s
                .health_policy_off
                .clone()
                .or_else(|| match &s.operational_state {
                    OperationalState::PolicyOff(m) => Some(m.clone()),
                    _ => None,
                });
            (s.metrics_summary.clone(), s.health_table_mode, policy_msg)
        };

        if let Some(msg) = policy_off_msg {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme.space(surco_tokens::Space::Sm))
                .p(theme.space(surco_tokens::Space::Xl))
                .child(
                    div()
                        .text_size(theme.scaled(14.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child("Telemetry disabled by organization policy"),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(msg)),
                )
                .into_any_element();
        }

        let top_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .text_size(theme.scaled(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.ink_primary())
                    .child("Four-Quadrant Factory Telemetry"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(small_btn(
                        "health-mode-toggle",
                        if table_mode {
                            "Switch to GPU Charts"
                        } else {
                            "Switch to Table"
                        },
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.health_table_mode = !s.health_table_mode;
                                cx.notify();
                            });
                        }),
                    ))
                    .child(small_btn(
                        "health-drill-work",
                        "Drill Down -> Work",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::Work);
                                cx.notify();
                            });
                        }),
                    )),
            );

        let Some(summary) = summary_opt else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .child(top_bar)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("Loading four-quadrant telemetry..."),
                )
                .into_any_element();
        };

        let body = if table_mode {
            render_health_table(&summary, theme)
        } else {
            render_health_quadrants(&summary, theme)
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(top_bar)
            .child(
                div()
                    .id("factory-health-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p(theme.space(surco_tokens::Space::Lg))
                    .child(body),
            )
            .into_any_element()
    }

    fn render_knowledge(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (sources, hits, proposals, knowledge_error, is_readonly) = {
            let s = self.store.read(cx);
            (
                s.knowledge_sources.clone(),
                s.knowledge_hits.clone(),
                s.learning_proposals.clone(),
                s.knowledge_error.clone(),
                s.is_read_only(),
            )
        };

        let search_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(div().flex_1().child(self.knowledge_search_input.clone()))
            .child(small_btn(
                "knowledge-search-btn",
                "Search",
                true,
                theme,
                cx.listener(|this, _, _, cx| {
                    let q = this.knowledge_search_input.read(cx).text().to_string();
                    this.connection
                        .update(cx, |c, cx| c.search_knowledge(q, cx));
                }),
            ))
            .child(small_btn(
                "knowledge-sync-all-btn",
                "Sync All",
                !is_readonly,
                theme,
                cx.listener(|this, _, _, cx| {
                    this.connection
                        .update(cx, |c, cx| c.sync_knowledge(None, cx));
                }),
            ));

        let mut scroll = div()
            .id("factory-knowledge-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Lg));

        if let Some(err) = knowledge_error {
            scroll = scroll.child(
                div()
                    .p(theme.space(surco_tokens::Space::Md))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.tone_danger_bg())
                    .border_1()
                    .border_color(theme.tone_danger_fg())
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.tone_danger_fg())
                    .child(SharedString::from(format!("Knowledge load error: {err}"))),
            );
        }

        if !hits.is_empty() {
            let mut hits_col = div()
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(section_label(
                    &format!("SEARCH RESULTS ({})", hits.len()),
                    theme,
                ));
            for hit in hits {
                hits_col = hits_col.child(
                    div()
                        .p(theme.space(surco_tokens::Space::Sm))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_col()
                        .gap(theme.space(surco_tokens::Space::Xs))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.tone_accent_fg())
                                .child(SharedString::from(format!(
                                    "{} :: {} (precedence {}, score {})",
                                    hit.source_id, hit.path, hit.precedence, hit.score
                                ))),
                        )
                        .child(
                            div()
                                .text_size(theme.scaled(12.0))
                                .text_color(theme.ink_body())
                                .child(SharedString::from(hit.snippet)),
                        ),
                );
            }
            scroll = scroll.child(hits_col);
        }

        let mut src_col = div()
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("AUTHORIZED KNOWLEDGE SOURCES ({})", sources.len()),
                theme,
            ));
        if sources.is_empty() {
            src_col = src_col.child(
                div()
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("No federated knowledge sources configured."),
            );
        }
        for src in sources {
            let sid = src.source_id.clone();
            let kind_str = match src.kind {
                KnowledgeSourceKind::Git => "git",
                KnowledgeSourceKind::Local => "local",
                KnowledgeSourceKind::Rag => "rag",
            };
            let mode_str = match src.mode {
                KnowledgeMode::Inject => "inject",
                KnowledgeMode::OnDemand => "on-demand",
                KnowledgeMode::Both => "both",
            };
            let sha_note = src
                .pinned_sha
                .as_deref()
                .map(|sha| format!(" | sha {sha}"))
                .unwrap_or_default();
            src_col = src_col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Xxs))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.scaled(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "{} [{kind_str} / {mode_str} / p{}]{}",
                                        src.source_id,
                                        src.precedence,
                                        if src.required { " REQUIRED" } else { "" }
                                    ))),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "{}{sha_note}",
                                        src.location
                                    ))),
                            ),
                    )
                    .child(small_btn(
                        &format!("knowledge-sync-{sid}"),
                        "Sync",
                        !is_readonly,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.sync_knowledge(Some(sid.clone()), cx));
                        }),
                    )),
            );
        }
        scroll = scroll.child(src_col);

        let mut prop_col = div()
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("LEARNING PROPOSALS / DRAFT PRS ({})", proposals.len()),
                theme,
            ));
        if proposals.is_empty() {
            prop_col = prop_col.child(
                div()
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child("No pending learning proposals."),
            );
        }
        for prop in proposals {
            let pid = prop.proposal_id.clone();
            let status_str = match prop.status {
                LearningProposalStatus::DraftPrOpen => "draft PR open",
                LearningProposalStatus::Merged => "merged",
                LearningProposalStatus::Dismissed => "dismissed",
                LearningProposalStatus::EvaluatedEffective => "effective",
                LearningProposalStatus::EvaluatedConfounded => "confounded",
                LearningProposalStatus::Reverted => "reverted",
            };
            let pr_label = prop
                .pr_number
                .map(|n| format!(" | PR #{n}"))
                .unwrap_or_default();
            prop_col = prop_col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Sm))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme.space(surco_tokens::Space::Xxs))
                            .child(
                                div()
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(prop.title)),
                            )
                            .child(
                                div()
                                    .text_size(theme.scaled(12.0))
                                    .text_color(theme.ink_body())
                                    .child(SharedString::from(prop.summary)),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(format!(
                                        "{} :: {} | {status_str}{pr_label}{}",
                                        prop.target_source_id,
                                        prop.target_path,
                                        if prop.requires_human_judge_review {
                                            " | human judge review"
                                        } else {
                                            ""
                                        }
                                    ))),
                            ),
                    )
                    .child(small_btn(
                        &format!("prop-dismiss-{pid}"),
                        "Dismiss",
                        !is_readonly,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.connection
                                .update(cx, |c, cx| c.dismiss_learning_proposal(pid.clone(), cx));
                        }),
                    )),
            );
        }
        scroll = scroll.child(prop_col);

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(search_bar)
            .child(scroll)
            .into_any_element()
    }

    fn render_settings(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (
            scope,
            ed_opt,
            is_admin,
            can_edit,
            is_remote,
            maintenance_reason,
            migration_applying,
            init_preview,
            init_preview_loading,
            init_submitting,
            init_show_yaml,
            scope_migrations,
        ) = {
            let s = self.store.read(cx);
            let sc = s.active_settings_scope;
            (
                sc,
                s.config_editors.get(&sc).cloned(),
                s.is_admin(),
                s.can_edit_config(sc),
                s.active_daemon.is_remote,
                s.maintenance_reason.clone(),
                s.migration_applying,
                s.init_preview.clone(),
                s.init_preview_loading,
                s.init_submitting,
                s.init_show_yaml,
                s.pending_config_migrations_for_scope(sc),
            )
        };

        let scope_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(theme.space(surco_tokens::Space::Lg))
            .py(theme.space(surco_tokens::Space::Sm))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .children(ConfigScope::ALL.into_iter().map(|sc| {
                        let active = sc == scope;
                        let suffix = if sc == ConfigScope::Organization {
                            " (Read-only ceiling)"
                        } else {
                            ""
                        };
                        div()
                            .id(SharedString::from(format!(
                                "settings-scope-{}",
                                sc.api_scope()
                            )))
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(if active {
                                theme.control_selected()
                            } else {
                                theme.surface_subtle()
                            })
                            .border_1()
                            .border_color(if active {
                                theme.control_selected_border()
                            } else {
                                theme.border_subtle()
                            })
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(format!("{}{suffix}", sc.label())))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.disarm_destructive();
                                let needs_load =
                                    !this.store.read(cx).config_editors.contains_key(&sc);
                                this.store.update(cx, |s, cx| {
                                    s.active_settings_scope = sc;
                                    cx.notify();
                                });
                                if needs_load {
                                    this.connection
                                        .update(cx, |c, cx| c.load_config_scope(sc, cx));
                                } else if sc == ConfigScope::Project {
                                    let should_preview = {
                                        let s = this.store.read(cx);
                                        s.is_admin()
                                            && s.init_preview.is_none()
                                            && s.maintenance_reason.is_none()
                                            && s.config_editors
                                                .get(&ConfigScope::Project)
                                                .is_some_and(|e| e.revision.is_none())
                                    };
                                    if should_preview {
                                        this.connection
                                            .update(cx, |c, cx| c.preview_project_init(cx));
                                    }
                                }
                            }))
                    })),
            )
            .when(maintenance_reason.is_none(), |row| {
                row.when_some(ed_opt.as_ref(), |row, ed| {
                    let can_save = !ed.read_only && can_edit && ed.is_dirty();
                    let show_diff = ed.show_diff_preview;
                    let draft_for_save = ed.draft_source.clone();
                    let rev_for_save = ed.revision.clone();
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .child(small_btn(
                                "settings-diff-toggle",
                                if show_diff {
                                    "Hide Diff"
                                } else {
                                    "Preview Diff"
                                },
                                true,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        if let Some(e) = s.config_editors.get_mut(&scope) {
                                            e.show_diff_preview = !e.show_diff_preview;
                                            cx.notify();
                                        }
                                    });
                                }),
                            ))
                            .when(can_edit, |actions| {
                                actions.child(small_btn(
                                    "settings-save-btn",
                                    "Save",
                                    can_save,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        let expected = match rev_for_save.clone() {
                                            Some(r) => ExpectedRevision::Revision { sha256: r },
                                            None => ExpectedRevision::Absent,
                                        };
                                        this.connection.update(cx, |c, cx| {
                                            c.save_config_scope(
                                                scope,
                                                draft_for_save.clone(),
                                                expected,
                                                cx,
                                            )
                                        });
                                    }),
                                ))
                            }),
                    )
                })
            });

        if let Some(reason) = maintenance_reason {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .child(scope_bar)
                .child(
                    div()
                        .flex_1()
                        .p(theme.space(Space::Lg))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .max_w(theme.scaled(520.0))
                                .p(theme.space(Space::Lg))
                                .rounded(theme.radius(RadiusStep::Sm))
                                .bg(theme.surface_raised())
                                .border_1()
                                .border_color(theme.tone_warning_fg())
                                .flex()
                                .flex_col()
                                .gap(theme.space(Space::Sm))
                                .child(
                                    div()
                                        .text_size(theme.scaled(13.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.tone_warning_fg())
                                        .child("Settings paused during Maintenance Mode"),
                                )
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.0))
                                        .text_color(theme.ink_body())
                                        .child(SharedString::from(reason)),
                                )
                                .child(div().flex().flex_row().child(primary_btn(
                                    "settings-maint-open-migrations-btn",
                                    "Open Migrations",
                                    true,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.jump_to_factory_section(
                                            FactorySection::Migrations,
                                            cx,
                                        );
                                    }),
                                ))),
                        ),
                )
                .into_any_element();
        }

        let Some(ed) = ed_opt else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .child(scope_bar)
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "Loading {} configuration...",
                            scope.label()
                        ))),
                )
                .into_any_element();
        };

        let role_readonly_banner = (scope != ConfigScope::Organization && !can_edit).then(|| {
            let msg = if scope == ConfigScope::Person && is_remote {
                "Remote servers do not maintain a personal host configuration layer."
            } else {
                "Read-only view: administrator role is required to edit or save configuration."
            };
            div()
                .px(theme.space(Space::Lg))
                .py(theme.space(Space::Sm))
                .bg(theme.surface_subtle())
                .border_b_1()
                .border_color(theme.border_subtle())
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(msg)
        });

        let empty_project_banner = (scope == ConfigScope::Project && ed.revision.is_none()).then(
            || {
                let mut callout = div()
                    .px(theme.space(Space::Lg))
                    .py(theme.space(Space::Md))
                    .bg(theme.surface_raised())
                    .border_b_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Sm))
                    .child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_primary())
                            .child("Project configuration (.yunta/config.yaml) is not initialized"),
                    );
                if is_admin {
                    callout = callout.child(self.render_inline_init_preview_box(
                        "settings-init",
                        "Initialize Starter Config",
                        init_preview.as_ref(),
                        init_preview_loading,
                        init_submitting,
                        init_show_yaml,
                        theme,
                        cx,
                    ));
                } else {
                    callout = callout.child(
                        div()
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(
                                "Ask a project Admin to initialize .yunta/config.yaml for this repository.",
                            ),
                    );
                }
                callout
            },
        );

        let advisory_migration_banner = (!scope_migrations.is_empty()).then(|| {
            let mut banner = div()
                .px(theme.space(Space::Lg))
                .py(theme.space(Space::Md))
                .bg(theme.tone_info_bg())
                .border_b_1()
                .border_color(theme.tone_info_fg())
                .flex()
                .flex_col()
                .gap(theme.space(Space::Sm));
            for item in scope_migrations {
                let item_apply = item.clone();
                banner = banner
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme.space(Space::Sm))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(theme.space(Space::Xxs))
                                    .child(
                                        div()
                                            .text_size(theme.scaled(12.5))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.tone_info_fg())
                                            .child(SharedString::from(format!(
                                                "Advisory config update: {}",
                                                item.summary
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(theme.type_px(TypeRole::Caption))
                                            .text_color(theme.ink_muted())
                                            .child(SharedString::from(format!(
                                                "{} | {}",
                                                item.target, item.id
                                            ))),
                                    ),
                            )
                            .child(if is_admin {
                                primary_btn(
                                    &format!("settings-apply-mig-{}", item.id),
                                    if migration_applying {
                                        "Applying..."
                                    } else {
                                        "Apply Migration"
                                    },
                                    !migration_applying,
                                    theme,
                                    cx.listener(move |this, _, window, cx| {
                                        this.arm_migration_sheet(
                                            vec![item_apply.clone()],
                                            true,
                                            window,
                                            cx,
                                        );
                                    }),
                                )
                                .into_any_element()
                            } else {
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(
                                        "Admin required (yunta migrate --apply --include-advisory)",
                                    )
                                    .into_any_element()
                            }),
                    )
                    .child(render_migration_preview_text(&item.preview, theme));
            }
            banner
        });

        let conflict_banner = ed.conflict_notice.as_ref().map(|msg| {
            let can_overwrite = !ed.read_only && can_edit;
            let overwrite_action = PendingDestructiveAction::OverwriteConfig(scope);
            let overwrite_armed = self.armed_state_for(&overwrite_action);
            div()
                .px(theme.space(surco_tokens::Space::Lg))
                .py(theme.space(surco_tokens::Space::Sm))
                .bg(theme.tone_warning_bg())
                .border_b_1()
                .border_color(theme.tone_warning_fg())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!("Conflict: {msg}"))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(Space::Xs))
                        .child(small_btn(
                            "settings-conflict-reload",
                            "Reload",
                            true,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.disarm_destructive();
                                this.connection
                                    .update(cx, |c, cx| c.load_config_scope(scope, cx));
                            }),
                        ))
                        .when(overwrite_armed.is_none(), |row| {
                            let action_arm = overwrite_action.clone();
                            row.child(small_btn(
                                "settings-conflict-overwrite",
                                "Overwrite Latest",
                                can_overwrite,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.arm_destructive(action_arm.clone(), cx);
                                }),
                            ))
                        })
                        .when_some(overwrite_armed, |row, unlocked| {
                            let action_confirm = overwrite_action;
                            row.child(small_btn(
                                "settings-conflict-overwrite-cancel",
                                "Cancel",
                                true,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.disarm_destructive();
                                    cx.notify();
                                }),
                            ))
                            .child(small_btn(
                                "settings-conflict-overwrite-confirm",
                                if unlocked {
                                    "Confirm Overwrite"
                                } else {
                                    "Wait 0.4s..."
                                },
                                can_overwrite && unlocked,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.try_confirm_destructive(
                                        &action_confirm,
                                        Instant::now(),
                                        cx,
                                    );
                                }),
                            ))
                        }),
                )
        });

        let looks_json = ed.draft_source.trim_start().starts_with('{');
        let right_preview: gpui::AnyElement = if ed.show_diff_preview {
            let diff_name = if looks_json {
                "config.json"
            } else {
                "config.yaml"
            };
            let rows = build_unified_diff(diff_name, &ed.saved_source, &ed.draft_source);
            let mut diff_col = div()
                .id("settings-diff-preview")
                .flex_1()
                .h_full()
                .overflow_y_scroll()
                .p(theme.space(surco_tokens::Space::Md))
                .bg(theme.surface_base())
                .border_l_1()
                .border_color(theme.border_subtle())
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption));
            for r in rows {
                let (bg, sig, fg) = match r.kind {
                    DiffLineKind::Added => (theme.tone_success_bg(), "+", theme.tone_success_fg()),
                    DiffLineKind::Removed => (theme.tone_danger_bg(), "-", theme.tone_danger_fg()),
                    DiffLineKind::HunkHeader => (theme.tone_info_bg(), "@", theme.tone_info_fg()),
                    DiffLineKind::Context => (gpui::transparent_black(), " ", theme.ink_body()),
                };
                diff_col = diff_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Sm))
                        .px(theme.space(surco_tokens::Space::Xs))
                        .bg(bg)
                        .child(div().text_color(fg).child(sig))
                        .child(div().text_color(fg).child(SharedString::from(r.raw_text))),
                );
            }
            diff_col.into_any_element()
        } else {
            let preview_lang = if looks_json {
                LanguageId::Json
            } else {
                LanguageId::Yaml
            };
            let highlighted = highlight_lines_for_language(preview_lang, &ed.draft_source);
            let mut prev_col = div()
                .id("settings-syntax-preview")
                .flex_1()
                .h_full()
                .overflow_y_scroll()
                .p(theme.space(surco_tokens::Space::Md))
                .bg(theme.surface_base())
                .border_l_1()
                .border_color(theme.border_subtle())
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption));
            for (idx, spans) in highlighted
                .into_iter()
                .take(MAX_SETTINGS_PREVIEW_LINES)
                .enumerate()
            {
                let mut line_runs = div().flex().flex_row();
                for sp in spans {
                    let col = sp
                        .role
                        .map(|r| theme.syntax_color(r))
                        .unwrap_or_else(|| theme.ink_body());
                    line_runs =
                        line_runs.child(div().text_color(col).child(SharedString::from(sp.text)));
                }
                prev_col = prev_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Sm))
                        .child(
                            div()
                                .w(px(28.0))
                                .text_color(theme.ink_disabled())
                                .child(SharedString::from(format!("{:>3}", idx + 1))),
                        )
                        .child(line_runs),
                );
            }
            prev_col.into_any_element()
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(scope_bar)
            .children(role_readonly_banner)
            .children(empty_project_banner)
            .children(advisory_migration_banner)
            .children(conflict_banner)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("settings-raw-editor")
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .p(theme.space(surco_tokens::Space::Md))
                            .child(self.settings_input.clone()),
                    )
                    .child(right_preview),
            )
            .into_any_element()
    }

    fn render_packs(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (packs, global_packs, is_remote) = {
            let s = self.store.read(cx);
            (
                s.packs.clone(),
                s.global_packs.clone(),
                s.active_daemon.is_remote,
            )
        };
        let render_pack_card = |pack: yunta_protocol::views::PackSummary| {
            let wf_count = pack.manifest.contents.workflows.len();
            let prompt_count = pack.manifest.contents.prompts.len();
            let skill_count = pack.manifest.contents.skills.len();
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(theme.border_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xs))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.scaled(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(format!(
                                    "{}/{} @ {}",
                                    pack.publisher, pack.name, pack.version
                                ))),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.ink_muted())
                                .child(SharedString::from(format!(
                                    "{} | {}",
                                    pack.source, pack.manifest.license
                                ))),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(pack.manifest.description)),
                )
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "workflows: {wf_count} | prompts: {prompt_count} | skills: {skill_count}"
                        ))),
                )
        };

        let mut col = div()
            .id("factory-packs-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(section_label(
                &format!("PROJECT PACKS ({})", packs.len()),
                theme,
            ));

        if packs.is_empty() {
            col = col.child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No project workflow packs installed."),
            );
        }
        for pack in packs {
            col = col.child(render_pack_card(pack));
        }

        if !is_remote {
            col = col.child(
                div()
                    .pt(theme.space(surco_tokens::Space::Md))
                    .child(section_label(
                        &format!("GLOBAL PACKS ({})", global_packs.len()),
                        theme,
                    )),
            );
            if global_packs.is_empty() {
                col = col.child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("No global workflow packs installed."),
                );
            }
            for pack in global_packs {
                col = col.child(render_pack_card(pack));
            }
        }
        col.into_any_element()
    }

    fn render_migrations(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (plan_opt, plan_err, maintenance_reason, is_admin, applying, daemon_notices) = {
            let s = self.store.read(cx);
            (
                s.migration_plan.clone(),
                s.migration_plan_error.clone(),
                s.maintenance_reason.clone(),
                s.is_admin(),
                s.migration_applying,
                s.daemon_status
                    .as_ref()
                    .map(daemon_notice_rows)
                    .unwrap_or_default(),
            )
        };

        let mut col = div()
            .id("factory-migrations-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(Space::Md));

        let blocking_items: Vec<PendingMigrationView> = plan_opt
            .as_ref()
            .map(|p| {
                p.items
                    .iter()
                    .filter(|item| item.severity == MigrationSeverity::Blocking)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let advisory_items: Vec<PendingMigrationView> = plan_opt
            .as_ref()
            .map(|p| {
                p.items
                    .iter()
                    .filter(|item| item.severity == MigrationSeverity::Advisory)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let (status_label, status_bg, status_fg) =
            if maintenance_reason.is_some() || !blocking_items.is_empty() {
                (
                    "Maintenance mode",
                    theme.tone_warning_bg(),
                    theme.tone_warning_fg(),
                )
            } else if plan_opt.is_none() {
                if plan_err.is_some() {
                    (
                        "Unavailable",
                        theme.tone_warning_bg(),
                        theme.tone_warning_fg(),
                    )
                } else {
                    ("Loading", theme.surface_subtle(), theme.ink_muted())
                }
            } else if !advisory_items.is_empty() {
                (
                    "Advisory updates available",
                    theme.tone_info_bg(),
                    theme.tone_info_fg(),
                )
            } else {
                (
                    "Up to date",
                    theme.tone_success_bg(),
                    theme.tone_success_fg(),
                )
            };

        let mut summary_card = div()
            .p(theme.space(Space::Md))
            .rounded(theme.radius(RadiusStep::Sm))
            .bg(theme.surface_raised())
            .border_1()
            .border_color(if maintenance_reason.is_some() {
                theme.tone_warning_fg()
            } else {
                theme.border_subtle()
            })
            .flex()
            .flex_col()
            .gap(theme.space(Space::Sm))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme.space(Space::Sm))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme.space(Space::Sm))
                            .child(section_label("STORAGE & CONFIG MIGRATIONS", theme))
                            .child(
                                div()
                                    .px(theme.space(Space::Sm))
                                    .py(theme.space(Space::Xxs))
                                    .rounded(theme.radius(RadiusStep::Xs))
                                    .bg(status_bg)
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(status_fg)
                                    .child(status_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(Space::Xs))
                            .when(!blocking_items.is_empty() && is_admin, |row| {
                                let items = blocking_items.clone();
                                row.child(primary_btn(
                                    "migrations-apply-blocking-btn",
                                    if applying {
                                        "Applying..."
                                    } else {
                                        "Apply Blocking Migrations"
                                    },
                                    !applying,
                                    theme,
                                    cx.listener(move |this, _, window, cx| {
                                        this.arm_migration_sheet(items.clone(), false, window, cx);
                                    }),
                                ))
                            })
                            .when(
                                blocking_items.is_empty() && !advisory_items.is_empty() && is_admin,
                                |row| {
                                    let items = advisory_items.clone();
                                    row.child(primary_btn(
                                        "migrations-apply-advisory-btn",
                                        if applying {
                                            "Applying..."
                                        } else {
                                            "Apply Advisory Migrations"
                                        },
                                        !applying,
                                        theme,
                                        cx.listener(move |this, _, window, cx| {
                                            this.arm_migration_sheet(
                                                items.clone(),
                                                true,
                                                window,
                                                cx,
                                            );
                                        }),
                                    ))
                                },
                            ),
                    ),
            );

        if let Some(ref reason) = maintenance_reason {
            summary_card = summary_card.child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.tone_warning_fg())
                    .child(SharedString::from(format!("Maintenance reason: {reason}"))),
            );
        }

        if let Some(ref plan) = plan_opt {
            summary_card = summary_card.child(
                div()
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(format!(
                        "schema: {} / {} | projections: {} / {} | pending: {}",
                        plan.schema_version,
                        plan.supported_schema_version,
                        plan.projection_version,
                        plan.supported_projection_version,
                        plan.items.len()
                    ))),
            );
        }

        if !is_admin && (!blocking_items.is_empty() || maintenance_reason.is_some()) {
            summary_card = summary_card.child(
                div()
                    .p(theme.space(Space::Sm))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.surface_base())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_body())
                    .child(
                        "Administrator role is required to apply migrations. Ask an administrator to run: yunta migrate --apply",
                    ),
            );
        }

        col = col.child(summary_card);
        if !daemon_notices.is_empty() {
            col = col.child(
                div()
                    .id("factory-daemon-notices")
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xxs))
                    .child(section_label("DAEMON", theme))
                    .children(
                        daemon_notices
                            .into_iter()
                            .map(|(text, tone)| toned_row(text, tone, theme)),
                    ),
            );
        }

        let Some(plan) = plan_opt else {
            if let Some(err_msg) = plan_err {
                return col
                    .child(
                        div()
                            .p(theme.space(Space::Md))
                            .rounded(theme.radius(RadiusStep::Sm))
                            .bg(theme.surface_raised())
                            .border_1()
                            .border_color(theme.border_subtle())
                            .flex()
                            .flex_col()
                            .gap(theme.space(Space::Xs))
                            .child(
                                div()
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_primary())
                                    .child("Migration plan unavailable"),
                            )
                            .child(
                                div()
                                    .text_size(theme.type_px(TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .child(SharedString::from(err_msg)),
                            ),
                    )
                    .into_any_element();
            }
            return col
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("Loading migration plan..."),
                )
                .into_any_element();
        };

        if plan.items.is_empty() {
            return col
                .child(
                    div()
                        .p(theme.space(Space::Md))
                        .rounded(theme.radius(RadiusStep::Sm))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("Storage schema, projections, and configuration are up to date."),
                )
                .into_any_element();
        }

        for item in plan.items {
            let item_apply = item.clone();
            let is_blocking = item.severity == MigrationSeverity::Blocking;
            let sev_label = if is_blocking { "blocking" } else { "advisory" };
            let dom_label = format_migration_domain(item.domain);
            let risk_label = format_migration_risk(item.risk);
            let rev_label = if item.reversible {
                "reversible"
            } else {
                "irreversible"
            };
            let backup_row = item.backup_path.as_ref().map(|bp| {
                div()
                    .px(theme.space(Space::Sm))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(theme.tone_info_bg())
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.tone_info_fg())
                    .child(SharedString::from(format!("Backup path: {bp}")))
            });

            col = col.child(
                div()
                    .p(theme.space(Space::Md))
                    .rounded(theme.radius(RadiusStep::Sm))
                    .bg(theme.surface_raised())
                    .border_1()
                    .border_color(if is_blocking {
                        theme.tone_warning_fg()
                    } else {
                        theme.border_subtle()
                    })
                    .flex()
                    .flex_col()
                    .gap(theme.space(Space::Xs))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme.space(Space::Sm))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(theme.space(Space::Sm))
                                    .child(
                                        div()
                                            .text_size(theme.scaled(12.5))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.ink_primary())
                                            .child(SharedString::from(item.summary)),
                                    )
                                    .child(
                                        div()
                                            .px(theme.space(Space::Xs))
                                            .py(theme.space(Space::Xxs))
                                            .rounded(theme.radius(RadiusStep::Xs))
                                            .bg(if is_blocking {
                                                theme.tone_warning_bg()
                                            } else {
                                                theme.tone_info_bg()
                                            })
                                            .font_family(mono_font_family())
                                            .text_size(theme.type_px(TypeRole::Caption))
                                            .text_color(if is_blocking {
                                                theme.tone_warning_fg()
                                            } else {
                                                theme.tone_info_fg()
                                            })
                                            .child(sev_label),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(theme.type_px(TypeRole::Caption))
                                            .text_color(theme.ink_muted())
                                            .child(SharedString::from(format!(
                                                "{dom_label} | {risk_label} | {rev_label}"
                                            ))),
                                    ),
                            )
                            .when(is_admin, |row| {
                                row.child(small_btn(
                                    &format!("migration-apply-item-{}", item.id),
                                    "Apply",
                                    !applying,
                                    theme,
                                    cx.listener(move |this, _, window, cx| {
                                        let include_adv =
                                            item_apply.severity == MigrationSeverity::Advisory;
                                        this.arm_migration_sheet(
                                            vec![item_apply.clone()],
                                            include_adv,
                                            window,
                                            cx,
                                        );
                                    }),
                                ))
                            }),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!(
                                "Target: {} | ID: {}",
                                item.target, item.id
                            ))),
                    )
                    .children(backup_row)
                    .when(!item.preview.trim().is_empty(), |card| {
                        card.child(render_migration_preview_text(&item.preview, theme))
                    }),
            );
        }

        col.into_any_element()
    }

    fn render_providers(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (providers, catalogs, probes) = {
            let s = self.store.read(cx);
            (
                s.providers.clone(),
                s.provider_models.clone(),
                s.provider_probes.clone(),
            )
        };
        let mut col = div()
            .id("factory-providers-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Md))
            .child(section_label(
                &format!("CONFIGURED PROVIDERS ({})", providers.len()),
                theme,
            ));

        if providers.is_empty() && catalogs.is_empty() {
            col = col.child(
                div()
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_muted())
                    .child("No provider binaries discovered."),
            );
        }

        let mut rendered_catalogs = std::collections::BTreeSet::new();
        for prov in providers {
            let catalog_opt = catalogs.iter().find(|c| c.provider == prov.id).cloned();
            if let Some(ref cat) = catalog_opt {
                rendered_catalogs.insert(cat.provider.clone());
            }
            let hosts = if prov.hosts.is_empty() {
                "no network egress".to_string()
            } else {
                prov.hosts.join(", ")
            };
            let mut card = div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .bg(theme.surface_raised())
                .border_1()
                .border_color(theme.border_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme.space(surco_tokens::Space::Xxs))
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(theme.scaled(12.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.ink_primary())
                                        .child(SharedString::from(format!(
                                            "{} ({})",
                                            prov.id, prov.binary
                                        ))),
                                )
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                        .text_color(theme.ink_muted())
                                        .child(SharedString::from(format!(
                                            "egress: {hosts}{}",
                                            if prov.loopback_ipc {
                                                " | loopback IPC"
                                            } else {
                                                ""
                                            }
                                        ))),
                                ),
                        )
                        .child(
                            div()
                                .px(theme.space(surco_tokens::Space::Sm))
                                .py(theme.space(surco_tokens::Space::Xxs))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                .bg(if prov.available {
                                    theme.tone_success_bg()
                                } else {
                                    theme.tone_danger_bg()
                                })
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(if prov.available {
                                    theme.tone_success_fg()
                                } else {
                                    theme.tone_danger_fg()
                                })
                                .child(if prov.available {
                                    "available"
                                } else {
                                    "missing"
                                }),
                        ),
                );
            if let Some(ref gw) = prov.gateway {
                use yunta_domain::config::GatewayAccess;
                use yunta_protocol::views::GatewayStatusState;

                let access = match gw.access {
                    GatewayAccess::Public => "public",
                    GatewayAccess::Private => "private",
                };
                let (gw_state_label, gw_bg, gw_fg) = match gw.state {
                    GatewayStatusState::Configured => (
                        "configured",
                        theme.tone_success_bg(),
                        theme.tone_success_fg(),
                    ),
                    GatewayStatusState::Dynamic => {
                        ("dynamic", theme.tone_info_bg(), theme.tone_info_fg())
                    }
                    GatewayStatusState::Invalid => {
                        ("invalid", theme.tone_danger_bg(), theme.tone_danger_fg())
                    }
                    GatewayStatusState::PolicyDenied => (
                        "policy denied",
                        theme.tone_danger_bg(),
                        theme.tone_danger_fg(),
                    ),
                };
                let origin = gw.origin.as_deref().unwrap_or(match gw.state {
                    GatewayStatusState::Dynamic => "dynamic (resolved at launch)",
                    GatewayStatusState::Configured => "managed",
                    _ => "unavailable",
                });
                let gw_box = div()
                    .pt(theme.space(surco_tokens::Space::Xs))
                    .border_t_1()
                    .border_color(theme.border_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xxs))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme.space(surco_tokens::Space::Xs))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(format!(
                                        "gateway: {} ({origin}, {access})",
                                        if gw.builtin {
                                            "yunta-server"
                                        } else {
                                            "declared"
                                        }
                                    ))),
                            )
                            .child(
                                div()
                                    .px(theme.space(surco_tokens::Space::Xs))
                                    .py(gpui::px(1.0))
                                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                    .bg(gw_bg)
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(gw_fg)
                                    .child(gw_state_label),
                            ),
                    );
                card = card.child(gw_box);
            }
            // What stops a session of the provider, in the launch value's own words.
            for issue in &prov.issues {
                card = card
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.tone_danger_fg())
                            .child(SharedString::from(format!(
                                "{} ({})",
                                issue.message, issue.code
                            ))),
                    )
                    .child(
                        div()
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(format!("fix: {}", issue.fix))),
                    );
            }
            card =
                card.child(self.render_provider_probe(&prov.id, probes.get(&prov.id), theme, cx));
            if let Some(cat) = catalog_opt {
                card = card.child(render_provider_catalog_block(&cat, theme));
            }
            col = col.child(card);
        }

        let extra_catalogs: Vec<ProviderModelCatalogView> = catalogs
            .into_iter()
            .filter(|c| !rendered_catalogs.contains(&c.provider))
            .collect();
        if !extra_catalogs.is_empty() {
            col = col.child(section_label("DISCOVERED MODEL CATALOGS", theme));
            for cat in extra_catalogs {
                col = col.child(
                    div()
                        .p(theme.space(Space::Md))
                        .rounded(theme.radius(RadiusStep::Sm))
                        .bg(theme.surface_raised())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .flex()
                        .flex_col()
                        .gap(theme.space(Space::Sm))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.scaled(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(cat.provider.clone())),
                        )
                        .child(render_provider_catalog_block(&cat, theme)),
                );
            }
        }
        col.into_any_element()
    }
}

impl FactoryWorkspaceView {
    /// The probe button of one provider's card and the last answer it got, painted as typed.
    fn render_provider_probe(
        &self,
        provider: &str,
        probe: Option<&ProviderProbe>,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let running = matches!(probe, Some(ProviderProbe::Running));
        let id = provider.to_string();
        let button = small_btn(
            &format!("provider-probe-{provider}"),
            if running { "Probing" } else { "Probe" },
            !running,
            theme,
            cx.listener(move |this, _, _, cx| {
                let id = id.clone();
                this.connection.update(cx, |c, cx| c.probe_provider(id, cx));
            }),
        );
        let rows = match probe {
            None => vec![(
                "Probe shows how this provider would launch on the daemon's machine and proves \
                 each step; no turn is sent."
                    .to_string(),
                Tone::Muted,
            )],
            Some(ProviderProbe::Running) => vec![(
                "The CLI starts inside the sandbox; no turn is sent.".to_string(),
                Tone::Muted,
            )],
            Some(ProviderProbe::Failed(fix)) => {
                vec![(format!("Probe failed: {fix}"), Tone::Danger)]
            }
            Some(ProviderProbe::Answered(result)) => provider_probe_rows(result),
        };
        div()
            .pt(theme.space(Space::Xs))
            .border_t_1()
            .border_color(theme.border_subtle())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xxs))
            .child(div().flex().flex_row().child(button))
            .children(
                rows.into_iter()
                    .map(|(text, tone)| toned_row(text, tone, theme)),
            )
    }
}

/// One monospaced caption row in the color of `tone`.
fn toned_row(text: String, tone: Tone, theme: &DesktopTheme) -> gpui::Div {
    div()
        .font_family(mono_font_family())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(match tone {
            Tone::Success => theme.tone_success_fg(),
            Tone::Danger => theme.tone_danger_fg(),
            Tone::Warning => theme.tone_warning_fg(),
            Tone::Info => theme.tone_info_fg(),
            Tone::Muted => theme.ink_muted(),
            Tone::Strong => theme.ink_primary(),
            _ => theme.ink_body(),
        })
        .when(tone == Tone::Strong, |row| {
            row.font_weight(gpui::FontWeight::SEMIBOLD)
        })
        .child(SharedString::from(text))
}

/// What the daemon says beside its status, each row with the tone it is painted in: each
/// warning, the missing trust store with its fix, and the note for a bundle on a machine with no
/// system roots file.
#[must_use]
pub fn daemon_notice_rows(status: &DaemonStatusView) -> Vec<(String, Tone)> {
    let mut rows = Vec::new();
    for notice in &status.notices {
        let tone = match notice.tone {
            DaemonNoticeTone::Problem => Tone::Danger,
            DaemonNoticeTone::Warning => Tone::Warning,
            DaemonNoticeTone::Note => Tone::Info,
        };
        rows.push((notice.text.clone(), tone));
        if let Some(fix) = &notice.fix {
            rows.push((format!("  fix: {fix}"), Tone::Muted));
        }
    }
    rows
}

/// The rows of one probe answer, each with the tone it is painted in: the CLI, what the machine
/// imposes, the plan part by part, the proof step by step and the verdict.
#[must_use]
pub fn provider_probe_rows(result: &ProviderProbeResult) -> Vec<(String, Tone)> {
    result
        .rows()
        .into_iter()
        .map(|row| {
            let tone = match row.tone {
                ProbeRowTone::Heading => Tone::Strong,
                ProbeRowTone::Body => Tone::Default,
                ProbeRowTone::Warning => Tone::Warning,
                ProbeRowTone::Problem => Tone::Danger,
                ProbeRowTone::Muted => Tone::Muted,
                ProbeRowTone::Ready => Tone::Success,
            };
            let text = row.text(|state| match state {
                ProbeStepState::Passed => "\u{2713}",
                ProbeStepState::Failed => "\u{2715}",
                ProbeStepState::NotRun => "\u{b7}",
            });
            (text, tone)
        })
        .collect()
}

impl Render for FactoryWorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prune_stale_destructive_arm(cx);
        let theme = self.store.read(cx).theme;
        let header = self.render_header(&theme, cx);
        let body = match self.active_section {
            FactorySection::StartRun => self.render_start_run(&theme, cx),
            FactorySection::Work => self.render_work(&theme, cx),
            FactorySection::Health => self.render_health(&theme, cx),
            FactorySection::Knowledge => self.render_knowledge(&theme, cx),
            FactorySection::Settings => self.render_settings(&theme, cx),
            FactorySection::Migrations => self.render_migrations(&theme, cx),
            FactorySection::Packs => self.render_packs(&theme, cx),
            FactorySection::Providers => self.render_providers(&theme, cx),
        };

        div()
            .id("factory-workspace-view-root")
            .track_focus(&self.focus)
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.surface_base())
            .child(header)
            .child(body)
    }
}

fn render_health_quadrants(
    summary: &yunta_domain::metrics::MetricsSummaryView,
    theme: &DesktopTheme,
) -> gpui::Div {
    let flow_card = match &summary.flow {
        Some(f) => render_flow_card(f, theme),
        None => render_policy_hidden_card("Flow", theme),
    };
    let quality_card = match &summary.quality_rework {
        Some(q) => render_quality_card(q, theme),
        None => render_policy_hidden_card("Quality & Rework", theme),
    };
    let harness_card = match &summary.harness_health {
        Some(h) => render_harness_card(h, theme),
        None => render_policy_hidden_card("Harness Health", theme),
    };
    let economics_card = match &summary.economics {
        Some(e) => render_economics_card(e, theme),
        None => render_policy_hidden_card("Economics", theme),
    };

    div()
        .flex()
        .flex_col()
        .gap(theme.space(surco_tokens::Space::Md))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(theme.space(surco_tokens::Space::Md))
                .child(flow_card)
                .child(quality_card),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(theme.space(surco_tokens::Space::Md))
                .child(harness_card)
                .child(economics_card),
        )
}

fn render_policy_hidden_card(title: &str, theme: &DesktopTheme) -> gpui::Div {
    div()
        .flex_1()
        .p(theme.space(surco_tokens::Space::Md))
        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
        .bg(theme.surface_raised())
        .border_1()
        .border_color(theme.border_subtle())
        .flex()
        .flex_col()
        .gap(theme.space(surco_tokens::Space::Sm))
        .child(section_label(title, theme))
        .child(
            div()
                .text_size(theme.scaled(12.0))
                .text_color(theme.ink_muted())
                .child("Hidden by organization metrics policy."),
        )
}

fn render_flow_card(f: &FlowMetrics, theme: &DesktopTheme) -> gpui::Div {
    let bars = vec![
        (f.total_runs as f32, theme.tone_accent_fg()),
        (f.delivered_runs as f32, theme.tone_success_fg()),
        (f.running_runs as f32, theme.tone_info_fg()),
        (f.waiting_runs as f32, theme.tone_warning_fg()),
    ];
    let median_s = f.median_duration_ms / 1_000;
    quadrant_card(
        "FLOW",
        &format!(
            "{} delivered / {} total runs",
            f.delivered_runs, f.total_runs
        ),
        &format!(
            "running: {} | waiting: {} | median: {}s",
            f.running_runs, f.waiting_runs, median_s
        ),
        bars,
        theme,
    )
}

fn render_quality_card(q: &QualityReworkMetrics, theme: &DesktopTheme) -> gpui::Div {
    let pct = (q.clean_delivery_rate_bps as f32) / 100.0;
    let bars = vec![
        (pct, theme.tone_success_fg()),
        ((q.total_reroutes as f32) * 10.0, theme.tone_warning_fg()),
        ((q.open_findings as f32) * 10.0, theme.tone_danger_fg()),
        (
            (q.quarantined_flaky_tests as f32) * 10.0,
            theme.tone_info_fg(),
        ),
    ];
    quadrant_card(
        "QUALITY & REWORK",
        &format!("{pct:.1}% clean delivery"),
        &format!(
            "reroutes: {} | open findings: {} | flaky: {}",
            q.total_reroutes, q.open_findings, q.quarantined_flaky_tests
        ),
        bars,
        theme,
    )
}

fn render_harness_card(h: &HarnessHealthMetrics, theme: &DesktopTheme) -> gpui::Div {
    let bars = vec![
        (h.confined_runs as f32, theme.tone_success_fg()),
        (h.untrusted_gated_runs as f32, theme.tone_info_fg()),
        (h.policy_refusals as f32, theme.tone_warning_fg()),
        (h.engine_faults as f32, theme.tone_danger_fg()),
    ];
    quadrant_card(
        "HARNESS HEALTH",
        &format!("{} confined | {} faults", h.confined_runs, h.engine_faults),
        &format!(
            "untrusted gated: {} | policy refusals: {}",
            h.untrusted_gated_runs, h.policy_refusals
        ),
        bars,
        theme,
    )
}

fn render_economics_card(e: &EconomicsMetrics, theme: &DesktopTheme) -> gpui::Div {
    let cache_ratio = if e.total_weighted_tokens > 0 {
        (e.total_cache_read_tokens as f32) / (e.total_weighted_tokens as f32) * 100.0
    } else {
        0.0
    };
    let bars = vec![
        (e.total_weighted_tokens as f32, theme.tone_accent_fg()),
        (e.total_cache_read_tokens as f32, theme.tone_success_fg()),
        (e.avg_weighted_tokens_per_run as f32, theme.tone_info_fg()),
    ];
    let dollars = (e.estimated_cost_cents as f32) / 100.0;
    quadrant_card(
        "ECONOMICS",
        &format!("${dollars:.2} est. | {cache_ratio:.0}% cache read"),
        &format!(
            "total: {} tok | avg/run: {} tok",
            e.total_weighted_tokens, e.avg_weighted_tokens_per_run
        ),
        bars,
        theme,
    )
}

fn quadrant_card(
    title: &str,
    headline: &str,
    detail: &str,
    bars: Vec<(f32, Hsla)>,
    theme: &DesktopTheme,
) -> gpui::Div {
    let baseline_col = theme.border_subtle();
    let chart = canvas(
        |bounds, _window, _cx| bounds,
        move |bounds, _pre, window, _cx| {
            paint_metric_bars(bounds, &bars, baseline_col, window);
        },
    )
    .w_full()
    .h(px(HEALTH_CHART_HEIGHT_PX));

    div()
        .flex_1()
        .p(theme.space(surco_tokens::Space::Md))
        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
        .bg(theme.surface_raised())
        .border_1()
        .border_color(theme.border_subtle())
        .flex()
        .flex_col()
        .gap(theme.space(surco_tokens::Space::Sm))
        .child(section_label(title, theme))
        .child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.scaled(13.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_primary())
                .child(SharedString::from(headline.to_string())),
        )
        .child(chart)
        .child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(SharedString::from(detail.to_string())),
        )
}

fn paint_metric_bars(
    bounds: Bounds<Pixels>,
    bars: &[(f32, Hsla)],
    baseline_col: Hsla,
    window: &mut Window,
) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 2.0 || h <= 2.0 || bars.is_empty() {
        return;
    }
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);

    let mut base = PathBuilder::stroke(px(1.0));
    base.move_to(point(px(ox), px(oy + h - 1.0)));
    base.line_to(point(px(ox + w), px(oy + h - 1.0)));
    if let Ok(path) = base.build() {
        window.paint_path(path, baseline_col);
    }

    let max_val = bars.iter().map(|(v, _)| v.max(0.0)).fold(1.0_f32, f32::max);
    let count = bars.len() as f32;
    let gap = 8.0_f32;
    let bar_w = ((w - gap * (count + 1.0)) / count).max(8.0);

    for (idx, &(val, col)) in bars.iter().enumerate() {
        let frac = (val.max(0.0) / max_val).clamp(0.06, 1.0);
        let bh = (h - 6.0) * frac;
        let bx = ox + gap + (idx as f32) * (bar_w + gap);
        let by = oy + (h - 2.0) - bh;
        let mut rect = PathBuilder::fill();
        rect.add_polygon(
            &[
                point(px(bx), px(by)),
                point(px(bx + bar_w), px(by)),
                point(px(bx + bar_w), px(oy + h - 2.0)),
                point(px(bx), px(oy + h - 2.0)),
            ],
            true,
        );
        if let Ok(path) = rect.build() {
            window.paint_path(path, col);
        }
    }
}

fn render_health_table(
    summary: &yunta_domain::metrics::MetricsSummaryView,
    theme: &DesktopTheme,
) -> gpui::Div {
    let mut rows: Vec<(&str, &str, String)> = Vec::new();
    if let Some(ref f) = summary.flow {
        rows.push(("Flow", "Total runs", f.total_runs.to_string()));
        rows.push(("Flow", "Delivered runs", f.delivered_runs.to_string()));
        rows.push((
            "Flow",
            "Running / Waiting",
            format!("{} / {}", f.running_runs, f.waiting_runs),
        ));
        rows.push((
            "Flow",
            "Median duration",
            format!("{}s", f.median_duration_ms / 1_000),
        ));
    } else {
        rows.push(("Flow", "Status", "Hidden by policy".to_string()));
    }
    if let Some(ref q) = summary.quality_rework {
        rows.push((
            "Quality",
            "Clean delivery rate",
            format!("{:.1}%", (q.clean_delivery_rate_bps as f32) / 100.0),
        ));
        rows.push(("Quality", "Total reroutes", q.total_reroutes.to_string()));
        rows.push(("Quality", "Open findings", q.open_findings.to_string()));
        rows.push((
            "Quality",
            "Quarantined flaky",
            q.quarantined_flaky_tests.to_string(),
        ));
    } else {
        rows.push(("Quality", "Status", "Hidden by policy".to_string()));
    }
    if let Some(ref h) = summary.harness_health {
        rows.push(("Harness", "Confined runs", h.confined_runs.to_string()));
        rows.push((
            "Harness",
            "Untrusted gated",
            h.untrusted_gated_runs.to_string(),
        ));
        rows.push(("Harness", "Policy refusals", h.policy_refusals.to_string()));
        rows.push(("Harness", "Engine faults", h.engine_faults.to_string()));
    } else {
        rows.push(("Harness", "Status", "Hidden by policy".to_string()));
    }
    if let Some(ref e) = summary.economics {
        rows.push((
            "Economics",
            "Total weighted tokens",
            e.total_weighted_tokens.to_string(),
        ));
        rows.push((
            "Economics",
            "Cache read tokens",
            e.total_cache_read_tokens.to_string(),
        ));
        rows.push((
            "Economics",
            "Avg weighted tokens/run",
            e.avg_weighted_tokens_per_run.to_string(),
        ));
        rows.push((
            "Economics",
            "Estimated cost",
            format!("${:.2}", (e.estimated_cost_cents as f32) / 100.0),
        ));
    } else {
        rows.push(("Economics", "Status", "Hidden by policy".to_string()));
    }

    let mut table = div()
        .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
        .border_1()
        .border_color(theme.border_subtle())
        .bg(theme.surface_raised())
        .flex()
        .flex_col();

    for (group, metric, value) in rows {
        table = table.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Sm))
                .border_b_1()
                .border_color(theme.border_subtle())
                .font_family(mono_font_family())
                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                .child(
                    div()
                        .w(px(110.0))
                        .text_color(theme.ink_muted())
                        .child(group),
                )
                .child(div().flex_1().text_color(theme.ink_body()).child(metric))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(value)),
                ),
        );
    }
    table
}

fn format_mq_state(state: MergeQueueItemState) -> &'static str {
    match state {
        MergeQueueItemState::Queued => "queued",
        MergeQueueItemState::Syncing => "syncing",
        MergeQueueItemState::Rejudging => "rejudging",
        MergeQueueItemState::AwaitingReapproval => "awaiting human reapproval",
        MergeQueueItemState::Repairing => "repairing",
        MergeQueueItemState::ReadyToMerge => "ready to merge",
        MergeQueueItemState::Merged => "merged",
        MergeQueueItemState::Evicted => "evicted",
        MergeQueueItemState::Paused => "paused",
    }
}

fn format_initiative_state(state: InitiativeState) -> &'static str {
    match state {
        InitiativeState::Defined => "defined",
        InitiativeState::Running => "running",
        InitiativeState::Paused => "paused",
        InitiativeState::Completed => "completed",
        InitiativeState::Aborted => "aborted",
        InitiativeState::Failed => "failed",
    }
}

fn format_stage_status(status: InitiativeStageStatus) -> &'static str {
    match status {
        InitiativeStageStatus::Pending => "pending",
        InitiativeStageStatus::Running => "running",
        InitiativeStageStatus::Succeeded => "succeeded",
        InitiativeStageStatus::NoChanges => "no changes",
        InitiativeStageStatus::Skipped => "skipped",
        InitiativeStageStatus::Failed => "failed",
        InitiativeStageStatus::MergedNeedsCompensation => "needs compensation",
    }
}

fn section_label(text: &str, theme: &DesktopTheme) -> gpui::Div {
    div()
        .text_size(theme.type_px(TypeRole::Caption))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.ink_muted())
        .child(SharedString::from(text.to_string()))
}

fn small_btn(
    id: &str,
    label: &str,
    enabled: bool,
    theme: &DesktopTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let mut btn = div()
        .id(SharedString::from(id.to_string()))
        .px(theme.space(Space::Sm))
        .py(theme.space(Space::Xxs))
        .rounded(theme.radius(RadiusStep::Xs))
        .border_1()
        .border_color(theme.border_default())
        .bg(theme.surface_base())
        .text_size(theme.type_px(TypeRole::Caption))
        .text_color(if enabled {
            theme.ink_primary()
        } else {
            theme.ink_disabled()
        })
        .child(SharedString::from(label.to_string()));
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(|st| st.bg(theme.control_highlight()))
            .on_click(on_click);
    }
    btn
}

fn primary_btn(
    id: &str,
    label: &str,
    enabled: bool,
    theme: &DesktopTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let mut btn = div()
        .id(SharedString::from(id.to_string()))
        .px(theme.space(Space::Md))
        .py(theme.space(Space::Xxs))
        .rounded(theme.radius(RadiusStep::Xs))
        .bg(if enabled {
            theme.control_primary_bg()
        } else {
            theme.surface_subtle()
        })
        .text_size(theme.type_px(TypeRole::Caption))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(if enabled {
            theme.control_primary_ink()
        } else {
            theme.ink_disabled()
        })
        .child(SharedString::from(label.to_string()));
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(|st| st.bg(theme.control_primary_highlight()))
            .on_click(on_click);
    }
    btn
}

fn parse_config_scope(scope: &str) -> Option<ConfigScope> {
    match scope.trim().to_ascii_lowercase().as_str() {
        "person" | "user" => Some(ConfigScope::Person),
        "project" => Some(ConfigScope::Project),
        "org" | "organization" => Some(ConfigScope::Organization),
        _ => None,
    }
}

fn render_migration_preview_text(preview: &str, theme: &DesktopTheme) -> gpui::Div {
    let mut box_div = div()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Xs))
        .bg(theme.surface_base())
        .border_1()
        .border_color(theme.border_subtle())
        .font_family(mono_font_family())
        .text_size(theme.type_px(TypeRole::Caption))
        .flex()
        .flex_col();
    let total_lines = preview.lines().count();
    let shown_lines = total_lines.min(MAX_MIGRATION_CARD_PREVIEW_LINES);
    for line in preview.lines().take(MAX_MIGRATION_CARD_PREVIEW_LINES) {
        let (bg, fg) = if line.starts_with('+') && !line.starts_with("+++") {
            (theme.tone_success_bg(), theme.tone_success_fg())
        } else if line.starts_with('-') && !line.starts_with("---") {
            (theme.tone_danger_bg(), theme.tone_danger_fg())
        } else if line.starts_with("@@") {
            (theme.tone_info_bg(), theme.tone_info_fg())
        } else {
            (gpui::transparent_black(), theme.ink_body())
        };
        box_div = box_div.child(
            div()
                .px(theme.space(Space::Xxs))
                .bg(bg)
                .text_color(fg)
                .child(SharedString::from(line.to_string())),
        );
    }
    let omitted = total_lines.saturating_sub(shown_lines);
    if omitted > 0 {
        let noun = if omitted == 1 { "line" } else { "lines" };
        box_div = box_div.child(
            div()
                .px(theme.space(Space::Xxs))
                .pt(theme.space(Space::Xxs))
                .text_color(theme.ink_muted())
                .child(SharedString::from(format!(
                    "... {omitted} more {noun} omitted"
                ))),
        );
    }
    box_div
}

fn render_provider_catalog_block(
    catalog: &ProviderModelCatalogView,
    theme: &DesktopTheme,
) -> gpui::Div {
    let (source_label, source_bg, source_fg) = match catalog.source {
        ModelDiscoverySource::Live => ("Live", theme.tone_success_bg(), theme.tone_success_fg()),
        ModelDiscoverySource::Observed => ("Observed", theme.tone_info_bg(), theme.tone_info_fg()),
        ModelDiscoverySource::RollingAliases => (
            "Rolling aliases",
            theme.surface_base(),
            theme.tone_accent_fg(),
        ),
        ModelDiscoverySource::Unavailable => (
            "Unavailable",
            theme.tone_warning_bg(),
            theme.tone_warning_fg(),
        ),
    };

    let mut badges = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(theme.space(Space::Xs));

    if catalog.supports_auto {
        badges = badges.child(
            div()
                .px(theme.space(Space::Sm))
                .py(theme.space(Space::Xxs))
                .rounded(theme.radius(RadiusStep::Xs))
                .bg(theme.tone_success_bg())
                .font_family(mono_font_family())
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.tone_success_fg())
                .child("Auto (provider default)"),
        );
    }

    badges = badges.child(
        div()
            .px(theme.space(Space::Sm))
            .py(theme.space(Space::Xxs))
            .rounded(theme.radius(RadiusStep::Xs))
            .bg(source_bg)
            .border_1()
            .border_color(theme.border_subtle())
            .font_family(mono_font_family())
            .text_size(theme.type_px(TypeRole::Caption))
            .text_color(source_fg)
            .child(source_label),
    );

    if let Some(ref default_model) = catalog.default_model {
        badges = badges.child(
            div()
                .font_family(mono_font_family())
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(SharedString::from(format!("default: {default_model}"))),
        );
    }

    let mut block = div()
        .pt(theme.space(Space::Xs))
        .border_t_1()
        .border_color(theme.border_subtle())
        .flex()
        .flex_col()
        .gap(theme.space(Space::Xs))
        .child(badges);

    if !catalog.models.is_empty() {
        block = block.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs))
                .children(catalog.models.iter().map(|model| {
                    div()
                        .px(theme.space(Space::Sm))
                        .py(theme.space(Space::Xxs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .border_1()
                        .border_color(theme.border_subtle())
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(model.clone()))
                })),
        );
    }

    if let Some(ref note) = catalog.note {
        block = block.child(
            div()
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(SharedString::from(note.clone())),
        );
    }

    block
}
