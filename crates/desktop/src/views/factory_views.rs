//! The sidebar and command palette open the same control-plane tabs. Runs owns
//! execution filters. Delivery groups work items, the merge queue and initiatives.
//! Each view uses the connected actor’s permissions and operational state.

mod execution;
mod initiatives;
mod settings;
mod work_items;
mod workspace_admin;
mod workspaces;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, point, prelude::*, px, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla,
    KeyDownEvent, MouseButton, PathBuilder, Pixels, Render, SharedString, Window,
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
    DaemonNoticeTone, DaemonStatusView, ExpectedRevision, MigrationSeverity, ModelDiscoverySource,
    PendingMigrationView, PreflightIssue, PreflightIssueKind, PreflightReport, ProjectInitView,
    ProviderModelCatalogView, RemediationAction, WorkflowInputKind, WorkflowInputView,
};

use crate::connection::DaemonConnection;
use crate::syntax::{build_unified_diff, highlight_lines_for_language, DiffLineKind, LanguageId};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::confirmation::ConfirmationSheet;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    format_migration_domain, format_migration_risk, format_run_status, ConfigScope, DesktopStore,
    FactorySection, OperationalState, ProviderProbe, StartField, WindowOrigin, WorkSubtab,
    CONFIRMATION_ARM_LOCK_MS,
};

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
    /// Removes a workspace by ID and revision.
    RemoveWorkspace { id: String, revision: u64 },
    /// Removes an organization by ID and revision.
    RemoveOrganization { id: String, revision: u64 },
    /// Removes a team by ID and revision.
    RemoveTeam { id: String, revision: u64 },
    /// Declines an incoming team operation Work Item.
    DeclineWorkItem(String),
}

/// Stateful GPUI entity rendering the on-demand factory control-plane views.
pub struct FactoryWorkspaceView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    confirmation: Option<Entity<ConfirmationSheet>>,
    origin: WindowOrigin,
    active_section: FactorySection,
    pub(crate) inbox_scroll: super::inbox::InboxScroll,
    focus: FocusHandle,
    workspace_name_input: Entity<TextInput>,
    start_workflow_input: Entity<TextInput>,
    start_request_input: Entity<TextInput>,
    /// The field of each text input of the workflow the form shows, by workflow and input.
    start_input_entities: BTreeMap<(String, String), Entity<TextInput>>,
    /// Where the focus sits on each choice input of the workflow the form shows.
    start_choice_focus: BTreeMap<(String, String), FocusHandle>,
    last_start_workflow: String,
    last_start_request: String,
    /// The text each field of [`Self::start_input_entities`] last showed or reported.
    last_start_inputs: BTreeMap<(String, String), String>,
    /// The count of the last focus move the store asked for that this view made.
    applied_start_focus: u64,
    catalog_search: Entity<TextInput>,
    workflow_name: Entity<TextInput>,
    naming_workflow: bool,
    knowledge_search_input: Entity<TextInput>,
    settings_input: Entity<TextInput>,
    settings: settings::Panel,
    last_settings_project: Option<String>,
    execution: execution::LaunchOptions,
    launch_scroll: gpui::ScrollHandle,
    work_workflow_input: Entity<TextInput>,
    work_request_input: Entity<TextInput>,
    work_op_inputs: BTreeMap<String, Entity<TextInput>>,
    init_inputs: BTreeMap<String, Entity<TextInput>>,
    last_work_workflow: String,
    last_work_request: String,
    ws_admin_inputs: BTreeMap<String, Entity<TextInput>>,
    last_settings_scope: ConfigScope,
    last_settings_yaml: String,
    last_daemon_id: String,
    pending_destructive: Option<(PendingDestructiveAction, Instant)>,
    _destructive_unlock_task: Option<gpui::Task<()>>,
}

pub(crate) fn run_destination(run: &yunta_protocol::views::RunView) -> Option<String> {
    run.target
        .as_ref()
        .map(workspaces::destination)
        .or_else(|| run.project.clone())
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
        let workspace_name_input = cx.new(|cx| TextInput::new("Workspace name", false, theme, cx));
        cx.subscribe(&workspace_name_input, |this, _, event, cx| match event {
            TextInputEvent::Changed(text) => this.store.update(cx, |s, cx| {
                if let Some(draft) = &mut s.workspace_picker.draft {
                    draft.name = text.clone();
                    s.workspace_picker.error = None;
                    cx.notify();
                }
            }),
            TextInputEvent::Submitted(_) => {
                this.connection.update(cx, |c, cx| c.create_workspace(cx))
            }
            TextInputEvent::Cancelled => this.store.update(cx, |s, cx| {
                if !s.workspace_picker.saving {
                    s.workspace_picker.draft = None;
                    cx.notify();
                }
            }),
            TextInputEvent::Left(_) => {}
        })
        .detach();
        let start_workflow_input = cx.new(|cx| {
            TextInput::new(
                "Workflow name (Enter to check preflight)...",
                false,
                theme,
                cx,
            )
            .with_leave_on_outside_press()
        });
        let start_request_input = cx.new(|cx| {
            TextInput::new(
                "Describe the change or task for this run...",
                true,
                theme,
                cx,
            )
            .with_submit_on_enter(false)
            .with_leave_on_outside_press()
        });
        let catalog_search = cx.new(|cx| TextInput::new("Find a workflow", false, theme, cx));
        let workflow_name = cx.new(|cx| TextInput::new("Workflow name", false, theme, cx));
        cx.subscribe(&catalog_search, |this, _, event, cx| {
            if matches!(event, TextInputEvent::Cancelled) {
                this.catalog_search.update(cx, |i, cx| i.clear(cx));
            }
            cx.notify();
        })
        .detach();
        cx.subscribe(&workflow_name, |this, _, event, cx| {
            match event {
                TextInputEvent::Submitted(_) => this.begin_workflow(cx),
                TextInputEvent::Cancelled => this.naming_workflow = false,
                _ => {}
            }
            cx.notify();
        })
        .detach();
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
        let work_workflow_input = cx.new(|cx| {
            TextInput::new("Workflow name (e.g. fragua)...", false, theme, cx)
                .with_submit_on_enter(false)
        });
        let work_request_input = cx.new(|cx| {
            TextInput::new(
                "Describe the request for this work item...",
                true,
                theme,
                cx,
            )
            .with_submit_on_enter(false)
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
                TextInputEvent::Left(_) => {
                    conn_wf.update(cx, |c, cx| c.commit_start_field(cx));
                }
                TextInputEvent::Cancelled => {}
            },
        )
        .detach();

        let store_req = store.clone();
        let conn_req = connection.clone();
        cx.subscribe(
            &start_request_input,
            move |this, _, event, cx| match event {
                TextInputEvent::Changed(req) => {
                    this.last_start_request = req.clone();
                    store_req.update(cx, |s, cx| {
                        let workflow = s.effective_start_workflow();
                        s.type_start_text(&workflow, &StartField::Request, req.clone());
                        cx.notify();
                    });
                }
                TextInputEvent::Submitted(_) | TextInputEvent::Left(_) => {
                    store_req.update(cx, |s, cx| {
                        let workflow = s.effective_start_workflow();
                        s.leave_start_field(&workflow, &StartField::Request);
                        cx.notify();
                    });
                    conn_req.update(cx, |c, cx| c.commit_start_field(cx));
                }
                TextInputEvent::Cancelled => {}
            },
        )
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
                TextInputEvent::Cancelled | TextInputEvent::Left(_) => {}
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
                if this.last_settings_scope != scope
                    || this.last_settings_project != store_s.read(cx).config_target(scope)
                {
                    return;
                }
                this.disarm_destructive();
                this.last_settings_yaml = text.clone();
                store_s.update(cx, |s, cx| {
                    if s.edit_config_draft(scope, text.clone()) {
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        let store_wi_wf = store.clone();
        cx.subscribe(&work_workflow_input, move |this, _, event, cx| {
            if let TextInputEvent::Changed(text) = event {
                this.last_work_workflow = text.clone();
                store_wi_wf.update(cx, |s, cx| {
                    s.work_inbox.submit_draft.workflow = text.clone();
                    s.work_inbox.submit_draft.error = None;
                    cx.notify();
                });
            }
        })
        .detach();

        let store_wi_req = store.clone();
        cx.subscribe(&work_request_input, move |this, _, event, cx| {
            if let TextInputEvent::Changed(text) = event {
                this.last_work_request = text.clone();
                store_wi_req.update(cx, |s, cx| {
                    s.work_inbox.submit_draft.request = text.clone();
                    s.work_inbox.submit_draft.error = None;
                    s.work_inbox.invalidate_diagnose();
                    cx.notify();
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
                this.start_choice_focus.clear();
                this.last_start_inputs.clear();
                this.last_settings_yaml.clear();
                this.settings = settings::Panel::new(theme, cx);
                this.last_settings_project = None;
                this.last_work_workflow.clear();
                this.last_work_request.clear();
                this.work_op_inputs.clear();
                this.init_inputs.clear();
                this.ws_admin_inputs.clear();
                this.catalog_search.update(cx, |i, cx| i.clear(cx));
                this.workflow_name.update(cx, |i, cx| i.clear(cx));
                this.naming_workflow = false;
                this.knowledge_search_input.update(cx, |i, cx| i.clear(cx));
                this.start_workflow_input.update(cx, |i, cx| i.clear(cx));
                this.start_request_input.update(cx, |i, cx| i.clear(cx));
                this.settings_input.update(cx, |i, cx| i.clear(cx));
                this.work_workflow_input.update(cx, |i, cx| i.clear(cx));
                this.work_request_input.update(cx, |i, cx| i.clear(cx));
            }
            let picker = &store.read(cx).workspace_picker;
            let name = picker
                .draft
                .as_ref()
                .map(|w| w.name.clone())
                .unwrap_or_default();
            let saving = picker.saving;
            this.workspace_name_input.update(cx, |i, cx| {
                i.set_theme(theme);
                i.set_disabled(saving, None);
                i.set_text(name, cx);
            });
            this.start_workflow_input
                .update(cx, |i, _| i.set_theme(theme));
            this.start_request_input
                .update(cx, |i, _| i.set_theme(theme));
            this.catalog_search.update(cx, |i, _| i.set_theme(theme));
            this.workflow_name.update(cx, |i, _| i.set_theme(theme));
            this.knowledge_search_input
                .update(cx, |i, _| i.set_theme(theme));
            this.settings_input.update(cx, |i, _| i.set_theme(theme));
            this.sync_settings_input(cx);
            this.sync_start_run_inputs(cx);
            this.execution.sync(store.read(cx));
            this.sync_workspace_admin_inputs(cx);
            this.sync_work_inbox_inputs(cx);
            this.sync_initiative_inputs(cx);
            this.prune_stale_destructive_arm(cx);
            cx.notify();
        })
        .detach();

        let initial_daemon_id = store.read(cx).active_daemon.id.clone();
        let applied_start_focus = store
            .read(cx)
            .start_run_focus
            .as_ref()
            .map_or(0, |(count, _)| *count);
        Self {
            store,
            connection,
            confirmation: None,
            origin: WindowOrigin::Main,
            active_section: FactorySection::Runs,
            inbox_scroll: Default::default(),
            focus: cx.focus_handle(),
            workspace_name_input,
            start_workflow_input,
            start_request_input,
            start_input_entities: BTreeMap::new(),
            start_choice_focus: BTreeMap::new(),
            last_start_workflow: String::new(),
            last_start_request: String::new(),
            last_start_inputs: BTreeMap::new(),
            applied_start_focus,
            catalog_search,
            workflow_name,
            naming_workflow: false,
            knowledge_search_input,
            settings_input,
            settings: settings::Panel::new(theme, cx),
            last_settings_project: None,
            execution: execution::LaunchOptions::default(),
            launch_scroll: gpui::ScrollHandle::new(),
            work_workflow_input,
            work_request_input,
            work_op_inputs: BTreeMap::new(),
            init_inputs: BTreeMap::new(),
            last_work_workflow: String::new(),
            last_work_request: String::new(),
            ws_admin_inputs: BTreeMap::new(),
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
            self.execution = execution::LaunchOptions::default();
        }
        self.active_section = section;
        if section == FactorySection::Settings {
            self.sync_settings_input(cx);
        } else if section == FactorySection::StartRun {
            self.sync_start_run_inputs(cx);
        } else if section == FactorySection::Workspaces {
            self.sync_workspace_admin_inputs(cx);
        } else if section == FactorySection::Delivery {
            self.sync_work_inbox_inputs(cx);
            self.sync_initiative_inputs(cx);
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

    #[must_use]
    pub fn start_choice_focus(&self, workflow: &str, name: &str) -> Option<&FocusHandle> {
        self.start_choice_focus
            .get(&(workflow.to_string(), name.to_string()))
    }

    /// Returns the number of managed custom Start Run text input entities.
    #[must_use]
    pub fn start_input_entity_count(&self) -> usize {
        self.start_input_entities.len()
    }

    /// Starts the run with what the form holds when Start is offered; a press while it is not
    /// sends nothing.
    pub fn trigger_start_run(&self, cx: &mut Context<Self>) {
        let run = {
            let s = self.store.read(cx);
            s.start_offered()
                .then(|| s.start_run_request_for(&s.effective_start_workflow()))
        };
        if let Some(run) = run {
            self.connection.update(cx, |c, cx| c.start_run(run, cx));
        }
    }

    /// The person picks `value` of the choice input `input`, with one click or one key: the form
    /// holds it, and asks again when what it holds changed.
    pub fn choose_start_input(&self, input: &str, value: &str, cx: &mut Context<Self>) {
        if !self.store.read(cx).start_form_takes_edits() {
            return;
        }
        self.store.update(cx, |s, cx| {
            let workflow = s.effective_start_workflow();
            s.choose_start_value(&workflow, input, value.to_string());
            cx.notify();
        });
        self.connection.update(cx, |c, cx| c.commit_start_field(cx));
    }

    /// Picks the value right of the one the choice input `input` shows (`forward`), or left of
    /// it; with none shown, the last or the first.
    fn step_start_choice(&self, input: &str, forward: bool, cx: &mut Context<Self>) {
        let value = {
            let s = self.store.read(cx);
            let workflow = s.effective_start_workflow();
            s.start_declared_inputs(&workflow)
                .iter()
                .find(|inp| inp.name == input)
                .and_then(|inp| {
                    let values = choice_values(inp);
                    let last = values.len().checked_sub(1)?;
                    let at = values
                        .iter()
                        .position(|value| value == s.start_shown(&workflow, inp));
                    let next = match (forward, at) {
                        (false, Some(i)) => i.saturating_sub(1),
                        (true, Some(i)) => (i + 1).min(last),
                        (false, None) => 0,
                        (true, None) => last,
                    };
                    values.get(next).cloned()
                })
        };
        if let Some(value) = value {
            self.choose_start_input(input, &value, cx);
        }
    }

    /// Moves the focus to the field the store last asked for, once per ask.
    fn apply_start_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (count, field, workflow) = {
            let s = self.store.read(cx);
            let Some((count, field)) = s.start_run_focus.clone() else {
                return;
            };
            (count, field, s.effective_start_workflow())
        };
        if count == self.applied_start_focus {
            return;
        }
        let handle = match &field {
            StartField::Request => Some(self.start_request_input.read(cx).focus_handle(cx)),
            StartField::Input(name) => {
                let key = (workflow, name.clone());
                self.start_input_entities
                    .get(&key)
                    .map(|entity| entity.read(cx).focus_handle(cx))
                    .or_else(|| self.start_choice_focus.get(&key).cloned())
            }
        };
        if let Some(handle) = handle {
            self.applied_start_focus = count;
            window.defer(cx, move |window, cx| window.focus(&handle, cx));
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
                self.active_section == FactorySection::Runs
                    && s.can_control_run(rid)
                    && s.runs.iter().any(|r| {
                        &r.id == rid && matches!(r.status, RunStatus::Running | RunStatus::Waiting)
                    })
            }
            PendingDestructiveAction::DeleteRun(rid) => {
                self.active_section == FactorySection::Runs
                    && s.can_delete_run(rid)
                    && s.runs.iter().any(|r| {
                        &r.id == rid
                            && matches!(
                                r.status,
                                RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed
                            )
                    })
            }
            PendingDestructiveAction::EvictQueueItem(item_id) => {
                self.active_section == FactorySection::Delivery
                    && s.work_subtab == WorkSubtab::MergeQueue
                    && s.merge_queue
                        .as_ref()
                        .is_some_and(|mq| mq.items.iter().any(|it| &it.item_id == item_id))
            }
            PendingDestructiveAction::AbortInitiative(init_id) => {
                self.active_section == FactorySection::Delivery
                    && s.work_subtab == WorkSubtab::Initiatives
                    && s.initiatives.iter().any(|it| &it.id == init_id)
            }
            PendingDestructiveAction::OverwriteConfig(scope) => {
                self.active_section == FactorySection::Settings
                    && s.active_settings_scope == *scope
                    && s.can_edit_config(*scope)
                    && !self.settings.editing(s)
                    && s.config_editors
                        .get(scope)
                        .is_some_and(|e| !e.read_only && e.conflict_notice.is_some())
            }
            PendingDestructiveAction::RemoveWorkspace { id, revision } => {
                self.active_section == FactorySection::Workspaces
                    && s.workspace_admin.active_tab
                        == crate::workspaces_model::WorkspaceAdminTab::Workspaces
                    && s.workspace_admin.workspaces.iter().any(|w| {
                        &w.id == id
                            && w.revision == *revision
                            && s.workspace_admin.can_manage_workspace(
                                w,
                                s.connected_role,
                                s.maintenance_reason.is_some(),
                            )
                    })
            }
            PendingDestructiveAction::RemoveOrganization { id, revision } => {
                self.active_section == FactorySection::Workspaces
                    && s.workspace_admin.active_tab
                        == crate::workspaces_model::WorkspaceAdminTab::Organizations
                    && s.workspace_admin.organizations.iter().any(|o| {
                        &o.id == id
                            && o.revision == *revision
                            && s.workspace_admin.can_manage_organization(
                                o,
                                s.connected_role,
                                s.maintenance_reason.is_some(),
                            )
                    })
            }
            PendingDestructiveAction::RemoveTeam { id, revision } => {
                self.active_section == FactorySection::Workspaces
                    && s.workspace_admin.active_tab
                        == crate::workspaces_model::WorkspaceAdminTab::Teams
                    && s.workspace_admin.teams.iter().any(|t| {
                        &t.id == id
                            && t.revision == *revision
                            && s.workspace_admin.can_manage_team(
                                t,
                                s.connected_role,
                                s.maintenance_reason.is_some(),
                            )
                    })
            }
            PendingDestructiveAction::DeclineWorkItem(item_id) => {
                self.active_section == FactorySection::Delivery
                    && s.work_subtab == WorkSubtab::WorkItems
                    && crate::workspaces_model::WorkInboxState::role_can_mutate(
                        s.connected_role,
                        s.maintenance_reason.is_some(),
                    )
                    && s.work_inbox.items.iter().any(|item| {
                        &item.id == item_id
                            && item.can_respond
                            && item.status == yunta_domain::workspaces::WorkStatus::Requested
                    })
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
            PendingDestructiveAction::RemoveWorkspace { id, revision } => {
                self.connection
                    .update(cx, |c, cx| c.remove_workspace(id, revision, cx));
            }
            PendingDestructiveAction::RemoveOrganization { id, revision } => {
                self.connection
                    .update(cx, |c, cx| c.remove_organization(id, revision, cx));
            }
            PendingDestructiveAction::RemoveTeam { id, revision } => {
                self.connection
                    .update(cx, |c, cx| c.remove_team(id, revision, cx));
            }
            PendingDestructiveAction::DeclineWorkItem(item_id) => {
                self.connection.update(cx, |c, cx| {
                    c.respond_work_item(
                        item_id,
                        yunta_domain::workspaces::WorkAction::Decline,
                        None,
                        cx,
                    )
                });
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
        let project = self.store.read(cx).config_target(scope);
        let scope_changed =
            scope != self.last_settings_scope || project != self.last_settings_project;
        if scope_changed {
            self.last_settings_project = project;
            self.disarm_destructive();
        }
        self.settings.sync(
            (scope, self.last_settings_project.clone()),
            self.store.read(cx).theme,
            disabled,
            cx,
        );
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
        let (wf, req, takes_edits, theme, active_wf, text_inputs, choice_inputs) = {
            let s = self.store.read(cx);
            let active_wf = s.effective_start_workflow();
            let declared: Vec<&WorkflowInputView> = s
                .start_declared_inputs(&active_wf)
                .iter()
                .filter(|inp| !inp.is_request)
                .collect();
            let text_inputs: Vec<(WorkflowInputView, String)> = declared
                .iter()
                .filter(|inp| choice_values(inp).is_empty())
                .map(|inp| ((*inp).clone(), s.start_shown(&active_wf, inp).to_string()))
                .collect();
            let choice_inputs: Vec<String> = declared
                .iter()
                .filter(|inp| !choice_values(inp).is_empty())
                .map(|inp| inp.name.clone())
                .collect();
            (
                s.start_draft().workflow.clone(),
                s.start_draft().request.clone(),
                s.start_form_takes_edits(),
                s.theme,
                active_wf,
                text_inputs,
                choice_inputs,
            )
        };
        if wf != self.last_start_workflow {
            self.last_start_workflow = wf.clone();
            self.start_workflow_input.update(cx, |inp, cx| {
                inp.set_disabled(!takes_edits, None);
                inp.set_text(wf, cx);
            });
        } else {
            self.start_workflow_input
                .update(cx, |inp, _| inp.set_disabled(!takes_edits, None));
        }
        if req != self.last_start_request {
            self.last_start_request = req.clone();
            self.start_request_input.update(cx, |inp, cx| {
                inp.set_disabled(!takes_edits, None);
                inp.set_text(req, cx);
            });
        } else {
            self.start_request_input
                .update(cx, |inp, _| inp.set_disabled(!takes_edits, None));
        }

        let text_keys: BTreeSet<(String, String)> = text_inputs
            .iter()
            .map(|(inp, _)| (active_wf.clone(), inp.name.clone()))
            .collect();
        self.start_input_entities
            .retain(|key, _| text_keys.contains(key));
        self.last_start_inputs
            .retain(|key, _| text_keys.contains(key));
        let choice_keys: BTreeSet<(String, String)> = choice_inputs
            .into_iter()
            .map(|name| (active_wf.clone(), name))
            .collect();
        self.start_choice_focus
            .retain(|key, _| choice_keys.contains(key));
        for key in choice_keys {
            self.start_choice_focus
                .entry(key)
                .or_insert_with(|| cx.focus_handle());
        }

        for (inp, desired) in text_inputs {
            let key = (active_wf.clone(), inp.name.clone());
            if let Some(entity) = self.start_input_entities.get(&key) {
                let last_seen = self
                    .last_start_inputs
                    .get(&key)
                    .map(String::as_str)
                    .unwrap_or("");
                if desired.as_str() != last_seen {
                    self.last_start_inputs.insert(key.clone(), desired.clone());
                    entity.update(cx, |ti, cx| {
                        ti.set_theme(theme);
                        ti.set_disabled(!takes_edits, None);
                        ti.set_text(desired, cx);
                    });
                } else {
                    entity.update(cx, |ti, _| {
                        ti.set_theme(theme);
                        ti.set_disabled(!takes_edits, None);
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
                    TextInput::new(placeholder, multiline, theme, cx)
                        .with_submit_on_enter(false)
                        .with_leave_on_outside_press()
                });
                entity.update(cx, |ti, cx| {
                    ti.set_disabled(!takes_edits, None);
                    if !desired.is_empty() {
                        ti.set_text(desired.clone(), cx);
                    }
                });
                self.last_start_inputs.insert(key.clone(), desired);
                let store_inp = self.store.clone();
                let conn_inp = self.connection.clone();
                let key_for_sub = key.clone();
                cx.subscribe(&entity, move |this, _, event, cx| {
                    let (workflow, name) = &key_for_sub;
                    let field = StartField::Input(name.clone());
                    match event {
                        TextInputEvent::Changed(text) => {
                            this.last_start_inputs
                                .insert(key_for_sub.clone(), text.clone());
                            store_inp.update(cx, |s, cx| {
                                s.type_start_text(workflow, &field, text.clone());
                                cx.notify();
                            });
                        }
                        TextInputEvent::Submitted(_) | TextInputEvent::Left(_) => {
                            store_inp.update(cx, |s, cx| {
                                s.leave_start_field(workflow, &field);
                                cx.notify();
                            });
                            conn_inp.update(cx, |c, cx| c.commit_start_field(cx));
                        }
                        TextInputEvent::Cancelled => {}
                    }
                })
                .detach();
                self.start_input_entities.insert(key, entity);
            }
        }
    }

    fn render_start_run(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (
            lines,
            workflows,
            active_wf,
            declared,
            start_err,
            init_preview,
            init_preview_loading,
            init_submitting,
            init_show_yaml,
            takes_edits,
            preflight_loading,
            is_admin,
            optional_expanded,
            report_ok,
        ) = {
            let s = self.store.read(cx);
            let active_wf = s.effective_start_workflow();
            (
                start_form_lines(s),
                s.start_workflows().to_vec(),
                active_wf.clone(),
                s.start_declared_inputs(&active_wf).to_vec(),
                s.start_run_error.clone(),
                s.init_preview.clone(),
                s.init_preview_loading,
                s.init_submitting,
                s.init_show_yaml,
                s.start_form_takes_edits(),
                s.start_run_preflight_loading,
                s.is_admin(),
                s.start_run_optional_inputs_expanded,
                s.start_settled_report().map(PreflightReport::ok),
            )
        };

        let request_inputs: Vec<&WorkflowInputView> =
            declared.iter().filter(|i| i.is_request).collect();
        let (required_inputs, optional_inputs): (Vec<&WorkflowInputView>, Vec<&WorkflowInputView>) =
            declared
                .iter()
                .filter(|i| !i.is_request)
                .partition(|i| i.needs_value());
        let request_required = request_inputs.iter().any(|i| i.needs_value());
        let request_desc = request_inputs
            .iter()
            .filter_map(|i| i.description.as_deref().map(str::trim))
            .find(|d| !d.is_empty());
        let optional_has_issue = optional_inputs.iter().any(|inp| {
            let field = StartField::Input(inp.name.clone());
            lines
                .iter()
                .any(|line| line.kind == StartLineKind::FieldIssue(field.clone()))
        });
        let show_optional = optional_expanded || optional_has_issue;

        let mut col = div()
            .id("factory-start-run-scroll")
            .track_scroll(&self.launch_scroll)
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
                .child(super::components::heading("Check readiness", 15., theme))
                .child(small_btn(
                    "start-run-recheck-btn",
                    if report_ok.is_some() || start_err.is_some() {
                        "Check again"
                    } else {
                        "Check readiness"
                    },
                    takes_edits && !preflight_loading,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        let wf = this.store.read(cx).effective_start_workflow();
                        this.connection.update(cx, |c, cx| c.run_preflight(wf, cx));
                    }),
                )),
        );

        let creating_workspace = {
            let s = self.store.read(cx);
            s.workspace_picker.draft.is_some()
                && s.workspace_admin
                    .can_create_unbound_workspace(s.connected_role, s.maintenance_reason.is_some())
        };

        for line in &lines {
            match line.kind {
                StartLineKind::Notice => {
                    col = col.child(
                        div()
                            .p(theme.space(Space::Md))
                            .rounded(theme.radius(RadiusStep::Sm))
                            .bg(theme.tone_warning_bg())
                            .border_1()
                            .border_color(theme.tone_warning_fg())
                            .text_size(theme.scaled(12.5))
                            .text_color(theme.tone_warning_fg())
                            .child(SharedString::from(line.text.clone())),
                    );
                }
                StartLineKind::Status => {
                    let tone = match report_ok {
                        Some(true) => theme.tone_success_fg(),
                        Some(false) => theme.tone_danger_fg(),
                        None => theme.ink_muted(),
                    };
                    col = col.child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(tone)
                            .child(SharedString::from(line.text.clone())),
                    );
                }
                StartLineKind::Warning => {
                    col = col.child(
                        div()
                            .text_size(theme.type_px(TypeRole::Caption))
                            .text_color(theme.tone_warning_fg())
                            .child(SharedString::from(line.text.clone())),
                    );
                }
                _ => {}
            }
        }

        let correcting = self.store.read(cx).start_correction.is_some();
        if let Some(original) = &self.store.read(cx).start_correction {
            let s = self.store.read(cx);
            let target = s
                .correction_source()
                .and_then(run_destination)
                .unwrap_or_else(|| "Destination unavailable".into());
            let scope = s
                .start_settled_report()
                .and_then(|report| report.target.as_ref())
                .map(|target| workspaces::target_scope(target, theme));
            col = col.child(
                div().flex().flex_col().gap(theme.space(Space::Sm))
                    .child(format!("Correction for r/{} · {target}", original.short_id()))
                    .children(scope)
                    .child(div().text_color(theme.ink_muted()).child(
                        "Commit your fix first. This starts a new run on the current base. The original stays stopped."
                    ))
                    .child(small_btn("start-leave-correction", "Back to new run",
                        !s.start_in_flight() && !s.init_submitting, theme,
                        cx.listener(|this, _, _, cx| {
                            this.connection.update(cx, |c, cx| c.prepare_correction(None, cx));
                        }))),
            );
        } else {
            col = col.child(self.workspace_picker(theme, cx));
            if creating_workspace {
                return col.into_any_element();
            }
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
            .child(super::components::heading("Workflow", 15., theme));

        if workflows.len() > 1 || workflows.first().is_some_and(|wf| wf.name != active_wf) {
            wf_card = wf_card.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme.space(Space::Xs))
                    .children(workflows.iter().map(|wf| {
                        let wf_name = wf.name.clone();
                        let selected = wf.name == active_wf;
                        let chip_id = format!("start-wf-chip-{}", wf.name);
                        let chip = div()
                            .id(SharedString::from(chip_id.clone()))
                            .debug_selector(|| chip_id)
                            .px(theme.space(Space::Sm))
                            .py(theme.scaled(5.))
                            .rounded(theme.scaled(6.))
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
                            .child(SharedString::from(wf.name.clone()));
                        if takes_edits {
                            chip.cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.connection
                                        .update(cx, |c, cx| c.run_preflight(wf_name.clone(), cx));
                                }))
                        } else {
                            chip
                        }
                    })),
            );
        }

        let request_heading = if request_required {
            "Request *"
        } else {
            "Request (optional)"
        };
        wf_card = wf_card
            .when(correcting, |card| card.child(active_wf.clone()))
            .when(!correcting, |card| {
                card.child(self.start_workflow_input.clone())
            })
            .child(super::components::heading(request_heading, 13., theme));
        if let Some(desc) = request_desc {
            wf_card = wf_card.child(
                div()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(desc.to_string())),
            );
        }
        wf_card = wf_card
            .child(
                div()
                    .debug_selector(|| "start-run-request-input".to_string())
                    .child(self.start_request_input.clone()),
            )
            .children(field_issue_lines(&lines, &StartField::Request, theme));

        for inp in &required_inputs {
            wf_card = wf_card.child(self.render_start_custom_input(
                &active_wf,
                inp,
                &lines,
                takes_edits,
                theme,
                cx,
            ));
        }

        if !optional_inputs.is_empty() {
            let opt_count = optional_inputs.len();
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
                        .debug_selector(|| "start-run-optional-inputs-toggle".to_string())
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
                for inp in &optional_inputs {
                    opt_section = opt_section.child(self.render_start_custom_input(
                        &active_wf,
                        inp,
                        &lines,
                        takes_edits,
                        theme,
                        cx,
                    ));
                }
            }
            wf_card = wf_card.child(opt_section);
        }

        if let Some(options) = self.render_execution(theme, cx) {
            wf_card = wf_card.child(options);
        }
        let caption = lines
            .iter()
            .find(|line| line.kind == StartLineKind::Caption)
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let (start_label, offered) = lines
            .iter()
            .find_map(|line| match line.kind {
                StartLineKind::Start { offered } => Some((line.text.clone(), offered)),
                _ => None,
            })
            .unwrap_or_default();
        let issues_anchor = gpui::ScrollAnchor::for_handle(self.launch_scroll.clone());
        let issue_link = issues_anchor.clone();
        let submit = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme.space(Space::Sm))
            .border_t_1()
            .border_color(theme.border_subtle())
            .px(theme.space(Space::Lg))
            .py(theme.space(Space::Sm))
            .child(
                div()
                    .min_w_0()
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(caption)),
            )
            .when(
                lines
                    .iter()
                    .any(|line| line.kind == StartLineKind::BlockerHeading),
                |row| {
                    row.child(small_btn(
                        "start-issues",
                        "Show blockers",
                        true,
                        theme,
                        cx.listener(move |_, _, window, cx| issue_link.scroll_to(window, cx)),
                    ))
                },
            )
            .child(
                primary_btn(
                    "start-run-submit-btn",
                    &start_label,
                    offered,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.trigger_start_run(cx);
                    }),
                )
                .px(theme.scaled(15.))
                .py(theme.scaled(7.))
                .rounded(theme.scaled(6.))
                .text_size(theme.scaled(13.))
                .flex_none()
                .debug_selector(|| "start-run-submit-btn".to_string()),
            );
        col = col.child(wf_card);

        if let Some(err) = start_err {
            col = col.child(self.render_raced_start_error(
                &err,
                is_admin,
                init_submitting,
                theme,
                cx,
            ));
        }

        let mut cards: Vec<Vec<&StartLine>> = Vec::new();
        for line in &lines {
            match line.kind {
                StartLineKind::BlockerHeading => cards.push(vec![line]),
                StartLineKind::BlockerMessage
                | StartLineKind::BlockerFix
                | StartLineKind::Remedy(_) => {
                    if let Some(card) = cards.last_mut() {
                        card.push(line);
                    }
                }
                _ => {}
            }
        }
        if !cards.is_empty() {
            let mut issues_col = div()
                .id("start-issues-list")
                .anchor_scroll(Some(issues_anchor))
                .flex()
                .flex_col()
                .gap(theme.space(Space::Sm))
                .child(section_label("PREFLIGHT BLOCKERS", theme));
            let mut init_box_drawn = false;
            for (idx, card) in cards.iter().enumerate() {
                issues_col = issues_col.child(self.render_blocker_card(
                    idx,
                    card,
                    is_admin,
                    &mut init_box_drawn,
                    init_preview.as_ref(),
                    init_preview_loading,
                    init_submitting,
                    init_show_yaml,
                    theme,
                    cx,
                ));
            }
            col = col.child(issues_col);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(col.min_h_0())
            .child(submit)
            .into_any_element()
    }

    fn render_start_custom_input(
        &self,
        active_wf: &str,
        inp: &WorkflowInputView,
        lines: &[StartLine],
        takes_edits: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let label = if inp.needs_value() {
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

        let key = (active_wf.to_string(), inp.name.clone());
        if let Some(entity) = self.start_input_entities.get(&key) {
            let selector = format!("start-input-text-{}", inp.name);
            field = field.child(div().debug_selector(|| selector).child(entity.clone()));
        } else {
            let kind = if matches!(inp.kind, WorkflowInputKind::Bool) {
                "bool"
            } else {
                "enum"
            };
            let mut row = div()
                .id(SharedString::from(format!(
                    "start-input-{kind}-{}",
                    inp.name
                )))
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme.space(Space::Xs));
            if let Some(focus) = self.start_choice_focus.get(&key) {
                let focus_click = focus.clone();
                let name_keys = inp.name.clone();
                row = row
                    .track_focus(focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_, _, window, cx| window.focus(&focus_click, cx)),
                    )
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                        match ev.keystroke.key.as_str() {
                            "left" => {
                                this.step_start_choice(&name_keys, false, cx);
                                cx.stop_propagation();
                            }
                            "right" => {
                                this.step_start_choice(&name_keys, true, cx);
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }));
            }
            for line in lines {
                let StartLineKind::Choice {
                    input,
                    value,
                    chosen,
                } = &line.kind
                else {
                    continue;
                };
                if input != &inp.name {
                    continue;
                }
                let chip_id = format!("start-input-{kind}-{}-{value}", inp.name);
                let chip = div()
                    .id(SharedString::from(chip_id.clone()))
                    .debug_selector(|| chip_id)
                    .px(theme.space(Space::Sm))
                    .py(theme.space(Space::Xxs))
                    .rounded(theme.radius(RadiusStep::Xs))
                    .bg(if *chosen {
                        theme.control_selected()
                    } else {
                        theme.surface_base()
                    })
                    .border_1()
                    .border_color(if *chosen {
                        theme.control_selected_border()
                    } else {
                        theme.border_subtle()
                    })
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(line.text.clone()));
                let (name_click, value_click) = (inp.name.clone(), value.clone());
                row = row.child(if takes_edits {
                    chip.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_start_input(&name_click, &value_click, cx);
                        }))
                } else {
                    chip
                });
            }
            field = field.child(row);
        }

        field
            .children(field_issue_lines(
                lines,
                &StartField::Input(inp.name.clone()),
                theme,
            ))
            .into_any_element()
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

    /// Paints one card of the issues no field shows from its lines: the heading, what the issue
    /// says, how to fix it, and the button that fixes it. The first card offering the project's
    /// initialization to an Admin holds the initialization preview.
    #[allow(clippy::too_many_arguments)]
    fn render_blocker_card(
        &self,
        idx: usize,
        card_lines: &[&StartLine],
        is_admin: bool,
        init_box_drawn: &mut bool,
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

        for line in card_lines {
            let text = SharedString::from(line.text.clone());
            card = match &line.kind {
                StartLineKind::BlockerHeading => card.child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.tone_warning_fg())
                        .child(text),
                ),
                StartLineKind::BlockerMessage => card.child(
                    div()
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_primary())
                        .child(text),
                ),
                StartLineKind::BlockerFix => card.child(
                    div()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child(text),
                ),
                StartLineKind::Remedy(RemediationAction::InitProject) if is_admin => {
                    if *init_box_drawn {
                        card
                    } else {
                        *init_box_drawn = true;
                        card.child(self.render_inline_init_preview_box(
                            &format!("start-init-{idx}"),
                            &line.text,
                            init_preview,
                            init_preview_loading,
                            init_submitting,
                            init_show_yaml,
                            theme,
                            cx,
                        ))
                    }
                }
                StartLineKind::Remedy(RemediationAction::InitProject) => {
                    card.child(div().flex().flex_row().child(small_btn(
                        &format!("preflight-view-settings-{idx}"),
                        &line.text,
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.jump_to_settings_scope(ConfigScope::Project, cx);
                        }),
                    )))
                }
                StartLineKind::Remedy(RemediationAction::EditConfig { scope }) => {
                    let target_scope = parse_config_scope(scope).unwrap_or(ConfigScope::Project);
                    card.child(div().flex().flex_row().child(small_btn(
                        &format!("preflight-edit-config-{idx}"),
                        &line.text,
                        true,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.jump_to_settings_scope(target_scope, cx);
                        }),
                    )))
                }
                StartLineKind::Remedy(RemediationAction::RunMigrate) => {
                    card.child(div().flex().flex_row().child(primary_btn(
                        &format!("preflight-open-migrations-{idx}"),
                        &line.text,
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.jump_to_factory_section(FactorySection::Migrations, cx);
                        }),
                    )))
                }
                StartLineKind::Remedy(RemediationAction::CheckProviders) => {
                    card.child(div().flex().flex_row().child(small_btn(
                        &format!("preflight-check-providers-{idx}"),
                        &line.text,
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.jump_to_factory_section(FactorySection::Providers, cx);
                        }),
                    )))
                }
                StartLineKind::Remedy(RemediationAction::InspectWorkflow { workflow }) => {
                    let workflow = workflow.clone();
                    card.child(div().flex().flex_row().child(small_btn(
                        &format!("preflight-inspect-wf-{idx}"),
                        &line.text,
                        true,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            let wf = workflow.clone();
                            let needs_load =
                                !this.store.read(cx).workflow_editors.contains_key(&wf);
                            this.store.update(cx, |s, cx| {
                                s.open_workflow_tab(wf.clone());
                                cx.notify();
                            });
                            if needs_load {
                                this.connection
                                    .update(cx, |c, cx| c.load_workflow_source(wf, cx));
                            }
                        }),
                    )))
                }
                _ => card,
            };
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
            let load = !maint
                && s.config_editors
                    .get(&scope)
                    .is_none_or(|ed| !ed.is_dirty() && ed.conflict_notice.is_none() && !ed.saving);
            (maint, load)
        };
        self.store.update(cx, |s, cx| {
            s.active_settings_scope = scope;
            if let Some(editor) = s.config_editors.get_mut(&scope) {
                editor.show_diff_preview = false;
            }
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
        use super::components::heading;
        let cur = self.active_section;
        let state = self.store.read(cx);
        let system = [
            FactorySection::Providers,
            FactorySection::Packs,
            FactorySection::Migrations,
        ];
        let title = match cur {
            FactorySection::StartRun if state.start_correction.is_some() => "Continue correction",
            _ if system.contains(&cur) => "System",
            _ => cur.label(),
        };
        div()
            .flex()
            .flex_shrink_0()
            .flex_wrap()
            .items_center()
            .gap(theme.scaled(10.))
            .px(theme.scaled(20.))
            .py(theme.scaled(14.))
            .border_b_1()
            .border_color(theme.border_subtle())
            .child(heading(title, 22., theme))
            .when(system.contains(&cur), |row| {
                row.children(system.into_iter().map(|section| {
                    let active = section == cur;
                    div()
                        .id(SharedString::from(format!("system-{}", section.label())))
                        .cursor_pointer()
                        .px(theme.scaled(10.))
                        .py(theme.scaled(5.))
                        .rounded(theme.scaled(6.))
                        .text_size(theme.scaled(13.))
                        .text_color(theme.ink_body())
                        .when(active, |tab| {
                            tab.bg(theme.control_selected())
                                .text_color(theme.tone_accent_fg())
                        })
                        .hover(|st| st.bg(theme.control_highlight()))
                        .child(section.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_to_factory_section(section, cx)
                        }))
                }))
            })
            .child(div().flex_1())
            .when(!state.active_daemon.is_preview, |bar| {
                bar.child(small_btn(
                    "factory-refresh-btn",
                    "Refresh",
                    true,
                    theme,
                    cx.listener(move |this, _, _, cx| {
                        this.connection.update(cx, |c, cx| {
                            if matches!(cur, FactorySection::Workflows | FactorySection::Runs) {
                                c.refresh_all(cx)
                            } else {
                                c.hydrate_factory_section(cur, cx)
                            }
                        });
                    }),
                ))
            })
            .into_any_element()
    }

    fn begin_workflow(&mut self, cx: &mut Context<Self>) {
        if !self.naming_workflow || self.active_section != FactorySection::Workflows {
            return;
        }
        let name = self.workflow_name.read(cx).text().trim().to_owned();
        let opened = self.store.update(cx, |s, cx| {
            let opened = s.create_workflow_draft(&name);
            cx.notify();
            opened
        });
        if opened {
            self.naming_workflow = false;
            self.workflow_name.update(cx, |i, cx| i.clear(cx));
            self.catalog_search.update(cx, |i, cx| i.clear(cx));
        }
    }

    fn catalog_controls(&self, t: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let state = self.store.read(cx);
        let row = div()
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .flex_shrink_0()
            .flex_wrap();
        if self.naming_workflow && state.can_create_workflow() {
            let name = self.workflow_name.read(cx).text().trim();
            let error = state.workflow_name_error(name);
            return div()
                .flex()
                .flex_col()
                .gap(t.scaled(6.))
                .flex_shrink_0()
                .child(
                    row.child(
                        div()
                            .flex_1()
                            .min_w(t.scaled(140.))
                            .child(self.workflow_name.clone()),
                    )
                    .child(small_btn(
                        "cancel-workflow",
                        "Cancel",
                        true,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.naming_workflow = false;
                            cx.notify();
                        }),
                    ))
                    .child(
                        primary_btn(
                            "create-workflow",
                            "Open in Studio",
                            error.is_none(),
                            t,
                            cx.listener(|this, _, _, cx| this.begin_workflow(cx)),
                        )
                        .debug_selector(|| "create-workflow".into()),
                    ),
                )
                .child(
                    div()
                        .text_size(t.scaled(12.))
                        .text_color(if !name.is_empty() && error.is_some() {
                            t.tone_danger_fg()
                        } else {
                            t.ink_muted()
                        })
                        .child(if name.is_empty() {
                            "Start a project draft. Review the destination in Studio before saving."
                        } else {
                            error.unwrap_or(
                                "Project draft · Unsaved until you choose Save in Studio.",
                            )
                        }),
                )
                .into_any_element();
        }
        row.child(
            div()
                .flex_1()
                .min_w(t.scaled(140.))
                .debug_selector(|| "workflow-search".into())
                .child(self.catalog_search.clone()),
        )
        .when(state.can_create_workflow(), |r| {
            r.child(
                primary_btn(
                    "new-workflow",
                    "New workflow",
                    true,
                    t,
                    cx.listener(|this, _, window, cx| {
                        this.naming_workflow = true;
                        window.focus(&this.workflow_name.read(cx).focus_handle(cx), cx);
                        cx.notify();
                    }),
                )
                .role(gpui::Role::Button)
                .aria_label("New workflow")
                .min_h(t.scaled(32.))
                .debug_selector(|| "new-workflow".into()),
            )
        })
        .into_any_element()
    }

    fn render_workflows(&self, t: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        use super::components::{heading, Icon};
        let controls = self.catalog_controls(t, cx);
        let state = self.store.read(cx);
        let mut body = div()
            .id("workflow-catalog")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(t.scaled(12.))
            .p(t.scaled(20.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_body())
            .child(controls);
        let catalog = state.workflow_catalog();
        if catalog.is_empty() {
            body = body
                .child(heading("No workflows available", 16., t))
                .child("Choose a project with workflows or inspect the installed packs.")
                .child(
                    div()
                        .flex()
                        .gap(t.scaled(8.))
                        .child(small_btn(
                            "workflow-packs",
                            "Packs",
                            true,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.jump_to_factory_section(FactorySection::Packs, cx)
                            }),
                        ))
                        .child(small_btn(
                            "workflow-workspaces",
                            "Workspaces",
                            true,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.jump_to_factory_section(FactorySection::Workspaces, cx)
                            }),
                        )),
                );
        }
        let search = self.catalog_search.read(cx).text().trim().to_lowercase();
        let mut previous_group = None;
        for workflow in catalog.iter().filter(|wf| {
            wf.name.to_lowercase().contains(&search)
                || wf.description.to_lowercase().contains(&search)
        }) {
            let name = workflow.name.clone();
            let group = if state.recent_workflows.contains(&name) {
                "Recent"
            } else {
                "Workflows"
            };
            if previous_group != Some(group) {
                if group == "Recent" || previous_group.is_some() {
                    body = body.child(heading(group, 14., t));
                }
                previous_group = Some(group);
            }
            let count = state.runs.iter().filter(|r| r.workflow == name).count();
            let scope = match &workflow.place {
                yunta_protocol::views::WorkflowPlace::Person => "Personal",
                yunta_protocol::views::WorkflowPlace::Project => "Project",
                yunta_protocol::views::WorkflowPlace::OtherProject { project } => project.as_str(),
            };
            body = body.child(
                div()
                    .id(SharedString::from(format!("workflow-catalog-{name}")))
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!("Open {name} in Studio")))
                    .debug_selector(|| format!("workflow-catalog-{name}"))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(t.scaled(14.))
                    .p(t.scaled(16.))
                    .flex_shrink_0()
                    .rounded(t.scaled(9.))
                    .border_1()
                    .border_color(t.border_subtle())
                    .hover(|st| st.bg(t.control_highlight()))
                    .child(Icon::Workflow.draw(t, 18., t.tone_accent_fg()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(t.scaled(4.))
                            .child(heading(name.clone(), 15., t))
                            .child(workflow.description.clone())
                            .child(
                                div()
                                    .text_color(t.ink_muted())
                                    .text_size(t.scaled(12.))
                                    .child(format!(
                                        "{scope} · {} · {}",
                                        super::components::plural(workflow.node_count, "node"),
                                        super::components::plural(count, "run")
                                    )),
                            ),
                    )
                    .child(Icon::Next.draw(t, 16., t.ink_body()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.open_workflow_tab(name.clone());
                            cx.notify();
                        });
                        this.connection
                            .update(cx, |c, cx| c.sync_active_session_data(cx));
                    })),
            );
        }
        if !catalog.is_empty() && previous_group.is_none() {
            body = body
                .child("No workflows match your search.")
                .child(small_btn(
                    "clear-workflow-search",
                    "Clear search",
                    true,
                    t,
                    cx.listener(|this, _, _, cx| {
                        this.catalog_search.update(cx, |i, cx| i.clear(cx));
                        cx.notify();
                    }),
                ));
        }
        body.into_any_element()
    }

    fn render_runs(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let status_filter = s.work_status_filter;
        let runs = &s.runs;
        let filters: [(Option<RunStatus>, &str); 6] = [
            (None, "All"),
            (Some(RunStatus::Waiting), "Waiting"),
            (Some(RunStatus::Running), "Running"),
            (Some(RunStatus::Stopped), "Stopped"),
            (Some(RunStatus::Finished), "Finished"),
            (Some(RunStatus::Closed), "Closed"),
        ];
        let filter_bar = div()
            .flex_wrap()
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
                    .flex_wrap()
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
            .when(
                matches!(self.origin, WindowOrigin::TearOff(_)) && s.can_open_start_form(),
                |bar| {
                    bar.child(
                        primary_btn(
                            "work-open-start-run-btn",
                            "+ New run",
                            true,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.jump_to_factory_section(FactorySection::StartRun, cx);
                            }),
                        )
                        .debug_selector(|| "work-open-start-run-btn".into()),
                    )
                },
            );

        let filtered: Vec<_> = runs
            .iter()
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
                let can_control = self.store.read(cx).can_control_run(&run.id);
                let can_delete = self.store.read(cx).can_delete_run(&run.id);
                let store = self.store.clone();
                let conn = self.connection.clone();
                let decision = run.decisions.iter().find(|d| d.open);
                let failure = run.failures.iter().rev().find(|f| {
                    decision.map_or(run.status == RunStatus::Stopped, |d| {
                        d.kind == yunta_domain::event::DecisionKind::Failure && f.node == d.node
                    })
                });
                let detail = failure
                    .map(crate::inbox::attempt_summary)
                    .or_else(|| decision.map(|d| format!("Awaiting review · {}", d.node)))
                    .unwrap_or_else(|| crate::workspace::format_run_progress(run));
                let label = decision.map_or("Open", |d| {
                    if self.store.read(cx).can_answer_decision(&d.id)
                        && self.store.read(cx).online()
                    {
                        "Review"
                    } else {
                        "View"
                    }
                });
                let target = decision
                    .map(|d| crate::inbox::InboxTarget::Decision(run.id.clone(), d.id.clone()));
                let open_id = run.id.to_string();
                let rid_delete = run.id.clone();
                use super::components::{
                    badge, heading, plural, run_identity, run_status, stage_name,
                };
                let (icon, fg, bg) = run_status(run.status, theme);
                let (key, title) = run_identity(run);
                let mut meta = Vec::new();
                meta.extend(run_destination(run));
                meta.push(format!("r/{}", run.id.short_id()));
                meta.push(run.workflow.clone());
                if let Some(target) = &run.target {
                    meta.push(plural(target.changed_paths.len(), "audited path"));
                }
                if let Some(step) = run
                    .route
                    .nodes
                    .iter()
                    .find(|n| matches!(n.status.as_str(), "running" | "waiting"))
                {
                    meta.push(stage_name(&step.path));
                }
                if let Some(branch) = &run.branch {
                    meta.push(format!("Branch {branch}"));
                }
                let title = if key.starts_with("r/") {
                    title
                } else {
                    format!("{key} · {title}")
                };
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
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .p(theme.scaled(15.))
                        .rounded(theme.scaled(9.))
                        .border_1()
                        .border_color(theme.border_subtle())
                        .hover(|st| st.bg(theme.control_highlight()))
                        .flex()
                        .items_center()
                        .gap(theme.scaled(12.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.show_run(&rid_open);
                                cx.notify();
                            });
                            this.connection
                                .update(cx, |c, cx| c.sync_active_session_data(cx));
                        }))
                        .child(icon.draw(theme, 17., fg))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(theme.scaled(4.))
                                .child(heading(title, 14., theme))
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.))
                                        .text_color(theme.ink_muted())
                                        .child(meta.join(" · ")),
                                )
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.))
                                        .text_color(if failure.is_some() {
                                            theme.tone_danger_fg()
                                        } else {
                                            theme.ink_body()
                                        })
                                        .child(detail),
                                ),
                        )
                        .child(badge(
                            if failure.is_some() && decision.is_some() {
                                "Failed step"
                            } else {
                                format_run_status(run.status)
                            },
                            fg,
                            bg,
                            theme,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(theme.space(surco_tokens::Space::Xs))
                                .when(!is_stopped || decision.is_some(), |r| {
                                    r.child(primary_btn(
                                        &format!("open-run-{}", run.id),
                                        label,
                                        true,
                                        theme,
                                        move |_, _, cx| {
                                            cx.stop_propagation();
                                            store.update(cx, |s, cx| {
                                                if let Some(case) = &target {
                                                    s.open_case(case);
                                                } else {
                                                    s.show_run(&open_id);
                                                }
                                                cx.notify();
                                            });
                                            conn.update(cx, |c, cx| c.sync_active_session_data(cx));
                                        },
                                    ))
                                })
                                .when(is_running_or_waiting && can_control, |r| {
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
                                            can_control && unlocked,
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
                                            can_control,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.arm_destructive(action_arm.clone(), cx);
                                            }),
                                        ))
                                    }
                                })
                                .when(is_stopped && can_control, |r| {
                                    r.child(resume_controls(run, &self.store, &self.connection, cx))
                                })
                                .when(is_deletable, |r| {
                                    let action =
                                        PendingDestructiveAction::DeleteRun(rid_delete.clone());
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
                                            can_delete && unlocked,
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
                                            can_delete,
                                            theme,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.arm_destructive(action_arm.clone(), cx);
                                            }),
                                        ))
                                    }
                                }),
                        ),
                );
            }
        }
        div()
            .id("factory-runs-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .child(rows)
            .into_any_element()
    }

    fn render_delivery(&self, theme: &DesktopTheme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.store.read(cx);
        let subtab = s.work_subtab;
        let work_items_count = s.work_inbox.items.len();
        let merge_queue = s.merge_queue.clone();
        let initiatives_count = s.initiatives.len();
        let is_readonly = s.is_read_only();
        let subtab_bar = div()
            .flex_wrap()
            .flex_shrink_0()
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
                    (
                        WorkSubtab::MergeQueue,
                        "merge-queue",
                        format!(
                            "Merge Queue ({})",
                            merge_queue.as_ref().map_or(0, |m| m.items.len())
                        ),
                    ),
                    (
                        WorkSubtab::WorkItems,
                        "work-items",
                        format!("Work items ({work_items_count})"),
                    ),
                    (
                        WorkSubtab::Initiatives,
                        "initiatives",
                        format!("Initiatives ({initiatives_count})"),
                    ),
                ]
                .into_iter()
                .map(|(tab, slug, label)| {
                    let active = tab == subtab;
                    div()
                        .id(SharedString::from(format!("work-subtab-{slug}")))
                        .role(gpui::Role::Button)
                        .aria_label(SharedString::from(label.clone()))
                        .debug_selector(|| format!("work-subtab-{slug}"))
                        .cursor_pointer()
                        .px(theme.space(surco_tokens::Space::Sm))
                        .py(theme.space(surco_tokens::Space::Xs))
                        .rounded(theme.scaled(5.))
                        .hover(|st| st.bg(theme.control_highlight()))
                        .when(active, |t| t.bg(theme.control_selected()))
                        .text_size(theme.scaled(13.))
                        .text_color(if active {
                            theme.tone_accent_fg()
                        } else {
                            theme.ink_muted()
                        })
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(SharedString::from(label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.disarm_destructive();
                            this.store.update(cx, |s, cx| {
                                s.work_subtab = tab;
                                cx.notify();
                            });
                            if tab == WorkSubtab::WorkItems {
                                this.connection
                                    .update(cx, |c, cx| c.load_work_items(None, cx));
                            }
                        }))
                }),
            );

        let content: gpui::AnyElement = match subtab {
            WorkSubtab::WorkItems => self.render_work_items(theme, cx),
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
            WorkSubtab::Initiatives => self.render_initiatives(theme, cx),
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
                        "View runs",
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.open_factory_tab(FactorySection::Runs);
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

    fn select_settings_scope(&mut self, sc: ConfigScope, cx: &mut Context<Self>) {
        self.disarm_destructive();
        self.settings.switch_scope(cx);
        let needs_load = !self.store.read(cx).config_editors.contains_key(&sc);
        self.store.update(cx, |s, cx| {
            s.active_settings_scope = sc;
            cx.notify();
        });
        if needs_load {
            self.connection
                .update(cx, |c, cx| c.load_config_scope(sc, cx));
        } else if sc == ConfigScope::Project {
            let should_preview = {
                let s = self.store.read(cx);
                s.is_admin()
                    && s.init_preview.is_none()
                    && s.maintenance_reason.is_none()
                    && s.config_editors
                        .get(&ConfigScope::Project)
                        .is_some_and(|e| e.revision.is_none())
            };
            if should_preview {
                self.connection
                    .update(cx, |c, cx| c.preview_project_init(cx));
            }
        }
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

        let editing = self.settings.editing(self.store.read(cx));
        let target = self.store.read(cx).config_target(scope);
        let scope_bar = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .gap(theme.space(Space::Sm))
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
                    .flex_wrap()
                    .gap(theme.space(surco_tokens::Space::Sm))
                    .id("settings-scopes")
                    .role(gpui::Role::TabList)
                    .aria_label("Settings scope")
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        let all = ConfigScope::ALL;
                        let Some(index) = all.iter().position(|sc| *sc == scope) else {
                            return;
                        };
                        let next = match event.keystroke.key.as_str() {
                            "left" => (index + all.len() - 1) % all.len(),
                            "right" => (index + 1) % all.len(),
                            "home" => 0,
                            "end" => all.len() - 1,
                            _ => return,
                        };
                        if let Some(&sc) = all.get(next) {
                            this.select_settings_scope(sc, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .children(ConfigScope::ALL.into_iter().map(|sc| {
                        let active = sc == scope;
                        let suffix = if sc == ConfigScope::Organization {
                            " · read only"
                        } else if self
                            .store
                            .read(cx)
                            .config_editors
                            .get(&sc)
                            .is_some_and(|ed| ed.is_dirty())
                        {
                            " •"
                        } else {
                            ""
                        };
                        div()
                            .id(SharedString::from(format!(
                                "settings-scope-{}",
                                sc.api_scope()
                            )))
                            .debug_selector(move || format!("settings-scope-{}", sc.api_scope()))
                            .role(gpui::Role::Tab)
                            .aria_label(sc.label())
                            .aria_selected(active)
                            .when(active, |b| {
                                b.track_focus(&self.settings.scope_focus)
                                    .focus_visible(|style| style.border_color(theme.border_focus()))
                            })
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
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.settings.scope_focus.focus(window, cx);
                                this.select_settings_scope(sc, cx);
                            }))
                    })),
            )
            .when(maintenance_reason.is_none(), |row| {
                row.when_some(ed_opt.as_ref(), |row, ed| {
                    if editing {
                        return row.child(self.settings_edit_actions(
                            can_edit && !ed.saving && !ed.read_only,
                            theme,
                            cx,
                        ));
                    }
                    let can_save = !ed.read_only
                        && can_edit
                        && ed.is_dirty()
                        && ed.fields.is_ok()
                        && !ed.saving
                        && ed.conflict_notice.is_none();
                    let show_diff = ed.show_diff_preview;
                    let draft_for_save = ed.draft_source.clone();
                    let rev_for_save = ed.revision.clone();
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme.space(surco_tokens::Space::Sm))
                            .flex_wrap()
                            .when(!show_diff, |bar| {
                                bar.child(self.settings_mode_button(scope, theme, cx))
                            })
                            .child(small_btn(
                                "settings-diff-toggle",
                                if show_diff {
                                    "Back to draft"
                                } else {
                                    "Review changes"
                                },
                                !editing && (ed.is_dirty() || show_diff),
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
                                actions.child(
                                    primary_btn(
                                        "settings-save-btn",
                                        if ed.saving { "Saving…" } else { "Save" },
                                        can_save,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            if target != this.store.read(cx).config_target(scope) {
                                                return;
                                            }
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
                                    )
                                    .debug_selector(|| "settings-save-btn".into()),
                                )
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
                        .flex_col()
                        .gap(theme.space(Space::Sm))
                        .child(
                            if scope == ConfigScope::Project
                                && !self.store.read(cx).config_project_available()
                            {
                                "Choose a project in New run to view its settings.".to_owned()
                            } else {
                                format!("Waiting for {} settings", scope.label())
                            },
                        )
                        .child(small_btn(
                            "settings-reload",
                            "Reload",
                            true,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.connection
                                    .update(cx, |c, cx| c.load_config_scope(scope, cx));
                            }),
                        )),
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
                if is_admin && !ed.is_dirty() && !editing {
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
                } else if !is_admin {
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
            let can_overwrite = !ed.read_only
                && can_edit
                && !editing
                && !ed.saving
                && ed.conflict_found_revision.is_some()
                && ed.fields.is_ok();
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
                            "Discard draft and reload",
                            !editing && !ed.saving,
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

        let shell = div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_hidden()
            .child(scope_bar);
        let notices = div()
            .flex()
            .flex_col()
            .flex_none()
            .children(role_readonly_banner)
            .children(empty_project_banner)
            .children(advisory_migration_banner)
            .children(conflict_banner);
        if !ed.show_diff_preview && !self.settings.advanced {
            return shell
                .child(self.render_settings_fields(&ed, notices, theme, cx))
                .into_any_element();
        }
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

        let raw = div()
            .id("settings-raw-editor")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_scroll()
            .p(theme.space(Space::Md))
            .child(self.settings_input.clone());
        shell
            .child(
                div()
                    .id("settings-advanced-notices")
                    .max_h(theme.scaled(165.))
                    .overflow_y_scroll()
                    .child(notices)
                    .when_some(ed.fields.as_ref().err(), |el, error| {
                        el.child(
                            div()
                                .px(theme.space(Space::Md))
                                .text_color(theme.tone_danger_fg())
                                .child(error.clone()),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .when(!ed.show_diff_preview, |row| row.child(raw))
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

/// What one line of the Start Run form is, which says where the paint draws it and in which
/// tone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartLineKind {
    /// Why the form cannot start a run at all: the role, or the connection still settling.
    Notice,
    /// The status of the form's report, in the words of [`PreflightReport::status`].
    Status,
    /// A warning the form's report carries.
    Warning,
    /// One value of the choice input `input`, side by side with the others; `chosen` when the
    /// field shows it.
    Choice {
        input: String,
        value: String,
        chosen: bool,
    },
    /// What an issue says at the field it names, in the issue's own words.
    FieldIssue(StartField),
    /// The heading of an issue no field shows, which opens its card among the blockers.
    BlockerHeading,
    /// What an issue no field shows says.
    BlockerMessage,
    /// How to fix an issue no field shows.
    BlockerFix,
    /// The button that fixes the issue of the card it closes.
    Remedy(RemediationAction),
    /// Why Start is not offered, or what a press does when it is.
    Caption,
    /// The Start button: `offered` when a press starts the run.
    Start { offered: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartLine {
    pub kind: StartLineKind,
    pub text: String,
}

impl StartLine {
    fn new(kind: StartLineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// Every line the Start Run form says, in the order a person reads them: why it cannot start a
/// run at all, or the status of its report and the report's warnings; the values of each choice
/// input; what each input issue says at the field it names; one card per issue no field shows
/// (its heading, words, fix and the button that fixes it); why Start is withheld; the Start
/// button. The paint draws these lines and no other text of theirs, so a test of this list reads
/// what the window says. No line judges a value: what the form says about one is the engine's.
#[must_use]
pub fn start_form_lines(s: &DesktopStore) -> Vec<StartLine> {
    use StartLineKind as Kind;

    let workflow = s.effective_start_workflow();
    let mut lines = Vec::new();
    let role_can_start = !s.is_read_only()
        && s.connected_role
            .is_some_and(|r| r.can_invoke(Method::RunStart));
    let creating_workspace = s.workspace_picker.draft.is_some()
        && s.workspace_admin
            .can_create_unbound_workspace(s.connected_role, s.maintenance_reason.is_some());
    if let Some(reason) = &s.maintenance_reason {
        lines.push(StartLine::new(
            Kind::BlockerHeading,
            "Daemon maintenance required",
        ));
        lines.push(StartLine::new(Kind::BlockerMessage, reason.clone()));
        lines.push(StartLine::new(
            Kind::BlockerFix,
            "Open Migrations and apply blocking migrations before starting runs.",
        ));
        lines.push(StartLine::new(
            Kind::Remedy(RemediationAction::RunMigrate),
            "Open Migrations",
        ));
    } else if !role_can_start {
        if !creating_workspace && (s.start_correction.is_some() || s.workspace_picker.allows_run())
        {
            lines.push(StartLine::new(Kind::Notice, start_role_notice(s)));
        }
    } else if !s.start_target_allows_run() || s.workspace_picker.draft.is_some() {
        // The workspace picker card shows destination guidance or the creation draft.
    } else {
        let status = if s.start_run_preflight_loading {
            "checking"
        } else {
            s.start_settled_report()
                .map_or("not checked", PreflightReport::status)
        };
        lines.push(StartLine::new(Kind::Status, format!("Status: {status}")));
    }
    let report = s.start_settled_report().filter(|_| s.can_start_run());
    for warning in report.iter().flat_map(|report| &report.warnings) {
        lines.push(StartLine::new(Kind::Warning, format!("Warning: {warning}")));
    }
    for inp in s
        .start_declared_inputs(&workflow)
        .iter()
        .filter(|inp| !inp.is_request)
    {
        let shown = s.start_shown(&workflow, inp);
        for value in choice_values(inp) {
            lines.push(StartLine::new(
                Kind::Choice {
                    input: inp.name.clone(),
                    chosen: value == shown,
                    value: value.clone(),
                },
                value,
            ));
        }
    }
    if let Some(report) = report {
        for issue in &report.issues {
            if let Some(field) = s.start_issue_field(&workflow, issue) {
                lines.push(StartLine::new(
                    Kind::FieldIssue(field),
                    issue.message.clone(),
                ));
            }
        }
        for issue in report
            .issues
            .iter()
            .filter(|issue| s.start_issue_field(&workflow, issue).is_none())
        {
            lines.push(StartLine::new(
                Kind::BlockerHeading,
                issue_heading(&issue.kind),
            ));
            lines.push(StartLine::new(Kind::BlockerMessage, issue.message.clone()));
            if !issue.fix.trim().is_empty() {
                lines.push(StartLine::new(Kind::BlockerFix, issue.fix.clone()));
            }
            let Some(action) = effective_remediation(issue) else {
                continue;
            };
            let label = match &action {
                RemediationAction::InitProject if s.is_admin() => Some("Initialize Project"),
                RemediationAction::InitProject => {
                    lines.push(StartLine::new(
                        Kind::BlockerFix,
                        "Ask a project Admin to initialize .yunta/config.yaml.",
                    ));
                    Some("View Project Settings")
                }
                RemediationAction::EditConfig { scope } => match parse_config_scope(scope) {
                    Some(ConfigScope::Person) => Some("Open Person Settings"),
                    Some(ConfigScope::Organization) => Some("View Organization Policy"),
                    Some(ConfigScope::Project) => Some("Open Project Settings"),
                    None => None,
                },
                RemediationAction::RunMigrate => Some("Open Migrations"),
                RemediationAction::CheckProviders => Some("Open Providers"),
                RemediationAction::InspectWorkflow { workflow } => (!workflow.trim().is_empty()
                    && !matches!(issue.kind, PreflightIssueKind::InputInvalid { .. }))
                .then_some("Inspect Workflow"),
            };
            if let Some(label) = label {
                lines.push(StartLine::new(Kind::Remedy(action), label));
            }
        }
    }
    lines.push(StartLine::new(Kind::Caption, start_caption(s, &workflow)));
    lines.push(StartLine::new(
        Kind::Start {
            offered: s.start_offered(),
        },
        if s.start_in_flight() {
            "Starting Run..."
        } else if s.start_correction.is_some() {
            "Start correction"
        } else {
            "Start Run"
        },
    ));
    lines
}

/// Why the form cannot start a run at all when the role is not known yet or cannot start one.
fn start_role_notice(s: &DesktopStore) -> &'static str {
    if s.connected_role.is_none() && !s.is_read_only() {
        "Connecting to daemon and checking role permissions..."
    } else {
        "Read-only role: starting workflow runs is disabled."
    }
}

/// The one line beside the Start button: why it is withheld, or what a press does.
fn start_caption(s: &DesktopStore, workflow: &str) -> String {
    if s.maintenance_reason.is_some() {
        return "Daemon is in Maintenance Mode; open Migrations to apply blocking migrations."
            .to_string();
    }
    let role_can_start = !s.is_read_only()
        && s.connected_role
            .is_some_and(|r| r.can_invoke(Method::RunStart));
    if !role_can_start {
        return start_role_notice(s).to_string();
    }
    if s.workspace_picker.draft.is_some() {
        return "Finish creating the workspace or cancel to start a run.".to_string();
    }
    if !s.start_target_allows_run() {
        return if s.start_correction.is_some() {
            "Check that the original is still stopped and you can run in its workspace.".to_string()
        } else {
            "Select a runnable workspace project before starting.".to_string()
        };
    }
    if s.start_in_flight() {
        return "Starting the run; the form holds still until the run exists or the daemon refuses it."
            .to_string();
    }
    if s.start_run_preflight_loading {
        return "Checking workflow readiness...".to_string();
    }
    if workflow.is_empty() {
        return "No workflow available to start.".to_string();
    }
    let Some(report) = s.start_settled_report() else {
        return if s.start_run_error.is_some() {
            "Readiness check failed. Choose Check again to retry.".to_string()
        } else {
            "Check readiness before launching this workflow.".to_string()
        };
    };
    if s.start_run_asked.as_ref() != Some(&s.start_run_request_for(workflow)) {
        return "Leave the field you changed to check its new value.".to_string();
    }
    if let Some(issue) = report.issues.first() {
        return issue_heading(&issue.kind);
    }
    if !s.start_target_matches(report) {
        return "The repository or target differs. Check its registration and run preflight again."
            .into();
    }
    if s.start_correction.is_some() {
        return "Start a linked run on the current base.".into();
    }
    "The engine checks these settings again before the run starts.".to_string()
}

/// The values a choice input offers side by side: `true` and `false` for a `bool`, the values
/// of an `enum` that lists them. Empty for an input a person types.
fn choice_values(inp: &WorkflowInputView) -> Vec<String> {
    match inp.kind {
        WorkflowInputKind::Bool => vec!["true".to_string(), "false".to_string()],
        WorkflowInputKind::Enum => inp.values.clone(),
        WorkflowInputKind::Text | WorkflowInputKind::Int | WorkflowInputKind::Document { .. } => {
            Vec::new()
        }
    }
}

/// The heading of the card of an issue no field shows.
fn issue_heading(kind: &PreflightIssueKind) -> String {
    match kind {
        PreflightIssueKind::ProjectNotInitialized => "Project configuration missing".to_string(),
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
        PreflightIssueKind::WorkflowInvalid { rule } => format!("Workflow check failed ({rule})"),
        PreflightIssueKind::InputMissing { input } => format!("Input `{input}` missing"),
        PreflightIssueKind::InputInvalid { input, .. } => format!("Input `{input}` invalid"),
        PreflightIssueKind::OverrideInvalid { rule } => {
            format!("Request choice refused ({rule})")
        }
        PreflightIssueKind::PolicyDenied { rule } => {
            format!("Denied by organization policy ({rule})")
        }
        PreflightIssueKind::ParallelRunsCap { active, limit } => {
            format!("Parallel run limit reached ({active} of {limit})")
        }
        PreflightIssueKind::BaseRefInvalid => "Invalid base git reference".to_string(),
        PreflightIssueKind::GatewayUnavailable { provider } => {
            format!("Gateway unavailable for `{provider}`")
        }
    }
}

/// The remediation an issue offers: its own, else the one its kind implies. An issue the
/// organization's policy states offers none of its kind's, since no local change fixes it.
fn effective_remediation(issue: &PreflightIssue) -> Option<RemediationAction> {
    issue.remediation.clone().or(match &issue.kind {
        PreflightIssueKind::ProjectNotInitialized => Some(RemediationAction::InitProject),
        PreflightIssueKind::Provider { .. } | PreflightIssueKind::GatewayUnavailable { .. } => {
            Some(RemediationAction::CheckProviders)
        }
        _ => None,
    })
}

/// The words each issue of `lines` says at `field`, painted under it.
fn field_issue_lines(
    lines: &[StartLine],
    field: &StartField,
    theme: &DesktopTheme,
) -> Vec<gpui::Div> {
    lines
        .iter()
        .filter(|line| matches!(&line.kind, StartLineKind::FieldIssue(at) if at == field))
        .map(|line| {
            div()
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.tone_danger_fg())
                .child(SharedString::from(line.text.clone()))
        })
        .collect()
}

impl Render for FactoryWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prune_stale_destructive_arm(cx);
        if self.active_section == FactorySection::StartRun {
            self.apply_start_focus(window, cx);
        }
        let theme = self.store.read(cx).theme;
        let header = self.render_header(&theme, cx);
        let body = match self.active_section {
            FactorySection::StartRun => self.render_start_run(&theme, cx),
            FactorySection::Inbox => {
                let width = super::components::pane_width(self.store.read(cx), self.origin, window);
                super::inbox::render(
                    &self.store,
                    &self.connection,
                    &mut self.inbox_scroll,
                    width,
                    cx,
                )
            }
            FactorySection::Workflows => self.render_workflows(&theme, cx),
            FactorySection::Runs => self.render_runs(&theme, cx),
            FactorySection::Delivery => self.render_delivery(&theme, cx),
            FactorySection::Workspaces => self.render_workspaces_admin(&theme, cx),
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
            .when(
                matches!(
                    self.active_section,
                    FactorySection::Settings | FactorySection::StartRun
                ),
                |root| {
                    root.tab_group()
                        .on_key_down(|event: &KeyDownEvent, window, cx| {
                            let stroke = &event.keystroke;
                            if stroke.key == "tab"
                                && !stroke.modifiers.platform
                                && !stroke.modifiers.control
                                && !stroke.modifiers.alt
                            {
                                if stroke.modifiers.shift {
                                    window.focus_prev(cx);
                                } else {
                                    window.focus_next(cx);
                                }
                                cx.stop_propagation();
                            }
                        })
                },
            )
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.surface_base())
            .when(self.active_section != FactorySection::Inbox, |root| {
                root.child(header)
            })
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

pub(crate) fn resume_controls(
    run: &yunta_protocol::views::RunView,
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    cx: &App,
) -> gpui::Div {
    let s = store.read(cx);
    let enabled = s.can_control_run(&run.id) && s.online();
    let theme = &s.theme;
    let review = s.resume_review.as_ref().is_some_and(|(id, rev, at)| {
        id == &run.id && *rev == run.revision && at.elapsed().as_secs() < 30
    });
    let id = run.id.clone();
    let revision = run.revision;
    let cancel = store.clone();
    let st = store.clone();
    let conn = connection.clone();
    let mut row = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(theme.scaled(6.));
    if review {
        row = row
            .child(
                div()
                    .text_size(theme.scaled(12.))
                    .child(format!("Keep this base · r{} · may spend tokens", revision)),
            )
            .child(small_btn(
                &format!("cancel-resume-{id}"),
                "Cancel",
                true,
                theme,
                move |_, _, cx| {
                    cx.stop_propagation();
                    cancel.update(cx, |s, cx| {
                        s.resume_review = None;
                        cx.notify();
                    });
                },
            ));
    }
    row.child(small_btn(
        &format!("resume-{id}"),
        if review {
            "Confirm resume"
        } else {
            "Resume…"
        },
        enabled,
        theme,
        move |_, _, cx| {
            cx.stop_propagation();
            let send = st.update(cx, |s, cx| {
                cx.notify();
                if !s.online()
                    || !s.can_control_run(&id)
                    || !s.runs.iter().any(|r| {
                        r.id == id && r.revision == revision && r.status == RunStatus::Stopped
                    })
                {
                    s.resume_review = None;
                    return false;
                }
                if review
                    && s.resume_review.take().is_some_and(|(rid, rev, at)| {
                        rid == id
                            && rev == revision
                            && at.elapsed().as_millis() >= 400
                            && at.elapsed().as_secs() < 30
                    })
                {
                    return true;
                }
                s.resume_review = Some((id.clone(), revision, Instant::now()));
                false
            });
            if send {
                conn.update(cx, |c, cx| {
                    c.run_lifecycle_action(Method::RunResume, id.clone(), cx)
                });
            }
        },
    ))
}

pub(crate) fn small_btn(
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
        .role(gpui::Role::Button)
        .aria_label(label.to_string())
        .child(SharedString::from(label.to_string()));
    if enabled {
        btn = btn
            .tab_index(0)
            .focus_visible(|b| b.border_1().border_color(theme.border_focus()))
            .cursor_pointer()
            .hover(|st| st.bg(theme.control_highlight()))
            .on_click(on_click);
    }
    btn
}

pub(super) fn primary_btn(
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
        .role(gpui::Role::Button)
        .aria_label(label.to_string())
        .child(SharedString::from(label.to_string()));
    if enabled {
        btn = btn
            .tab_index(0)
            .focus_visible(|b| b.border_1().border_color(theme.border_focus()))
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
