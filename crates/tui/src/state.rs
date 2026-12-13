//! Pure, deterministic TUI state machine (`TuiApp`) testable headlessly
//! against [`ratatui::backend::TestBackend`] at 60x24, 80x24, and 120x35.
//!
//! Reads only `yunta-protocol` views and emits protocol-only [`Effect`] values.
//! Never references internal engine run-state types or folds raw events.

use std::collections::{BTreeMap, VecDeque};

use surco_tty::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseKind};
use yunta_domain::document::Receipt;
use yunta_domain::event::{Event, RunStatus};
use yunta_domain::id::{DecisionId, RunId, RunnerName};
use yunta_domain::initiative::InitiativeView;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{MergeQueueStatusView, RunPruneResult};
use yunta_protocol::views::{
    DaemonStatusView, ProviderStatusView, RunView, VoiceMessage, WorkflowGraphView,
    WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::views::ordered_runs;

use crate::intent::{fuzzy_rank, Effect, News, SettingsScope, TextEditBuffer};
use crate::plan_review_state::{PlanPlaceKind, PlanReviewState, MIN_FULL_COLS, MIN_FULL_ROWS};

/// Maximum live voice messages retained in memory per run (`200` lines).
pub const MAX_VOICE_LINES: usize = 200;

/// Default token grant increment when pressing `g` / `Space g` on a run.
const DEFAULT_TOKEN_GRANT_AMOUNT: u64 = 500_000;

/// Default viewport columns assumed before the first terminal resize event.
const DEFAULT_VIEWPORT_COLS: u16 = 120;

/// Default viewport rows assumed before the first terminal resize event.
const DEFAULT_VIEWPORT_ROWS: u16 = 35;

/// Exit reason returned by [`crate::runtime::run_tui_with_initial_view`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiExit {
    /// Clean operator exit (`q` at root view or EOF).
    Normal,
    /// Interrupted via `Ctrl+C` at base view (maps to exit code `130`).
    Interrupted,
}

/// Initial screen selected when opening the TUI from the CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialView {
    /// Open on the grouped Runs cockpit (`yunta` or `yunta tui`).
    Runs,
    /// Open directly on the Run Detail / Map view (`yunta status <run>`).
    Run(RunId),
    /// Open directly on the waiting Plan Review Desk (`yunta decide <run>`).
    Decide(RunId),
}

/// Top-level screen in the native Ratatui TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenId {
    Today,
    Runs,
    StartForm,
    RunMap,
    LiveSession,
    PlanReview,
    Settings,
}

/// Sub-tab inside the Work cockpit (`Runs`, `Queue`, `Initiatives`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkTab {
    Runs,
    Queue,
    Initiatives,
}

/// Detail sub-tab inside `RunMap` (`DAG`, `Voice`, `Receipt`, `Events`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunDetailTab {
    Dag,
    Voice,
    Receipt,
    Events,
}

impl RunDetailTab {
    /// Advances to the next Run Detail tab.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Dag => Self::Voice,
            Self::Voice => Self::Receipt,
            Self::Receipt => Self::Events,
            Self::Events => Self::Dag,
        }
    }
}

/// Active connection and revision-continuity telemetry shown in the top bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionState {
    pub connected: bool,
    pub resyncing: bool,
    pub last_revision: u64,
    pub detail: Option<String>,
    pub stale_notice: Option<String>,
}

impl Default for ConnectionState {
    fn default() -> Self {
        Self {
            connected: true,
            resyncing: false,
            last_revision: 0,
            detail: None,
            stale_notice: None,
        }
    }
}

/// Pending 2-step confirmation for destructive lifecycle commands (`close`, `delete`, `prune`).
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleConfirm {
    pub title: String,
    pub consequence: String,
    pub effect: Effect,
}

/// Focused field inside [`StartFormState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartField {
    Workflow,
    Request,
    Gate(usize),
    Input(usize),
}

/// State of the interactive Start Run form.
#[derive(Debug, Clone, Default)]
pub struct StartFormState {
    pub selected_workflow: usize,
    pub workflow_detail: Option<WorkflowSourceView>,
    pub focus: Option<StartField>,
    pub typing: bool,
    pub request: TextEditBuffer,
    pub selected_gates: BTreeMap<String, Option<String>>,
    pub inputs: BTreeMap<String, TextEditBuffer>,
}

impl StartFormState {
    /// Returns the currently focused field (defaulting to `Workflow`).
    #[must_use]
    pub fn active_field(&self) -> StartField {
        self.focus.unwrap_or(StartField::Workflow)
    }

    /// Returns gate names in deterministic sorted order.
    #[must_use]
    pub fn gate_names(&self) -> Vec<String> {
        self.workflow_detail
            .as_ref()
            .map(|wf| wf.gates.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns custom input names excluding `"request"`.
    #[must_use]
    pub fn custom_input_names(&self) -> Vec<String> {
        self.workflow_detail
            .as_ref()
            .map(|wf| {
                wf.inputs
                    .iter()
                    .filter(|name| name.as_str() != "request")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Cycles the gate at `gate_idx` through `None ("ask") -> opt[0] -> ... -> None`.
    pub fn cycle_gate(&mut self, gate_idx: usize, forward: bool) {
        let Some(wf) = &self.workflow_detail else {
            return;
        };
        let names: Vec<String> = wf.gates.keys().cloned().collect();
        let Some(gate_name) = names.get(gate_idx) else {
            return;
        };
        let Some(options) = wf.gates.get(gate_name) else {
            return;
        };
        if options.is_empty() {
            return;
        }
        let current = self.selected_gates.get(gate_name).cloned().flatten();
        let next = match current {
            None => {
                if forward {
                    options.first().cloned()
                } else {
                    options.last().cloned()
                }
            }
            Some(ref cur) => {
                let pos = options.iter().position(|o| o == cur);
                match pos {
                    Some(i) if forward => options.get(i + 1).cloned(),
                    Some(0) => None,
                    Some(i) => options.get(i - 1).cloned(),
                    None => options.first().cloned(),
                }
            }
        };
        self.selected_gates.insert(gate_name.clone(), next);
    }
}

/// Scoped CAS configuration buffer inside `ScreenId::Settings`.
#[derive(Debug, Clone, Default)]
pub struct ScopeConfigState {
    pub loaded: bool,
    pub dirty: bool,
    pub revision: Option<String>,
    pub source: String,
}

/// Output produced by handling one input event or daemon [`News`] message.
#[derive(Debug, Clone, Default)]
pub struct UpdateOutcome {
    pub effects: Vec<Effect>,
    pub handled: bool,
    pub exit: Option<TuiExit>,
    pub suspend: bool,
}

impl UpdateOutcome {
    #[must_use]
    pub fn ignored() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn handled(effects: Vec<Effect>) -> Self {
        Self {
            effects,
            handled: true,
            exit: None,
            suspend: false,
        }
    }
}

/// Complete native Ratatui TUI application state machine.
#[derive(Debug, Clone)]
pub struct TuiApp {
    pub screen: ScreenId,
    pub work_tab: WorkTab,
    pub run_detail_tab: RunDetailTab,
    pub initial_view: InitialView,
    pub bootstrapped: bool,
    pub viewport: (u16, u16),
    pub terminal_focused: bool,
    pub connection: ConnectionState,

    pub runs: Vec<RunView>,
    pub show_all_runs: bool,
    pub selected_run_id: Option<RunId>,
    pub run_filter: TextEditBuffer,
    pub filter_active: bool,
    pub prior_filter_text: String,
    pub pending_g_prefix: bool,
    pub space_chord: bool,

    pub workflows: Vec<WorkflowSummaryView>,
    pub workflow_graphs: BTreeMap<String, WorkflowGraphView>,
    pub run_graphs: BTreeMap<RunId, WorkflowGraphView>,
    pub start_form: StartFormState,

    pub active_run: Option<RunView>,
    pub active_receipt: Option<(RunId, Receipt)>,
    pub active_events: Option<(RunId, Vec<Event>)>,
    pub pending_open_run: Option<RunId>,
    pub pending_open_decision_run: Option<RunId>,
    pub pending_open_decision: Option<DecisionId>,
    pub selected_node: usize,
    pub runner_override: Option<String>,

    pub voice: VecDeque<VoiceMessage>,
    pub voice_scroll: usize,
    pub voice_tailing: bool,
    pub voice_unread_below: usize,
    pub steer_input: TextEditBuffer,
    pub steering: bool,

    pub plan_review: Option<PlanReviewState>,
    pub daemon_status: Option<DaemonStatusView>,
    pub providers: Vec<ProviderStatusView>,
    pub merge_queue: Option<MergeQueueStatusView>,
    pub selected_queue_item: usize,
    pub initiatives: Vec<InitiativeView>,
    pub selected_initiative: usize,

    pub settings_scope: SettingsScope,
    pub person_config: ScopeConfigState,
    pub project_config: ScopeConfigState,
    pub org_config: ScopeConfigState,
    pub settings_edit_line: TextEditBuffer,
    pub editing_settings: bool,

    pub lifecycle_confirm: Option<LifecycleConfirm>,
    pub last_prune_preview: Option<RunPruneResult>,
    pub notice: Option<String>,
    pub last_error: Option<ProtocolError>,
}

impl Default for TuiApp {
    fn default() -> Self {
        Self::new()
    }
}

impl TuiApp {
    /// Creates a new TUI app starting on the grouped `Runs` cockpit.
    #[must_use]
    pub fn new() -> Self {
        Self::with_initial_view(InitialView::Runs)
    }

    /// Creates a new TUI app targeting `initial` (`Runs`, `Run`, or `Decide`).
    #[must_use]
    pub fn with_initial_view(initial: InitialView) -> Self {
        let (screen, pending_open_run, pending_open_decision_run) = match &initial {
            InitialView::Runs => (ScreenId::Runs, None, None),
            InitialView::Run(id) => (ScreenId::RunMap, Some(id.clone()), None),
            InitialView::Decide(id) => (ScreenId::RunMap, Some(id.clone()), Some(id.clone())),
        };
        Self {
            screen,
            work_tab: WorkTab::Runs,
            run_detail_tab: RunDetailTab::Dag,
            initial_view: initial,
            bootstrapped: false,
            viewport: (DEFAULT_VIEWPORT_COLS, DEFAULT_VIEWPORT_ROWS),
            terminal_focused: true,
            connection: ConnectionState::default(),
            runs: Vec::new(),
            show_all_runs: false,
            selected_run_id: None,
            run_filter: TextEditBuffer::new(),
            filter_active: false,
            prior_filter_text: String::new(),
            pending_g_prefix: false,
            space_chord: false,
            workflows: Vec::new(),
            workflow_graphs: BTreeMap::new(),
            run_graphs: BTreeMap::new(),
            start_form: StartFormState::default(),
            active_run: None,
            active_receipt: None,
            active_events: None,
            pending_open_run,
            pending_open_decision_run,
            pending_open_decision: None,
            selected_node: 0,
            runner_override: None,
            voice: VecDeque::new(),
            voice_scroll: 0,
            voice_tailing: true,
            voice_unread_below: 0,
            steer_input: TextEditBuffer::new(),
            steering: false,
            plan_review: None,
            daemon_status: None,
            providers: Vec::new(),
            merge_queue: None,
            selected_queue_item: 0,
            initiatives: Vec::new(),
            selected_initiative: 0,
            settings_scope: SettingsScope::Project,
            person_config: ScopeConfigState::default(),
            project_config: ScopeConfigState::default(),
            org_config: ScopeConfigState::default(),
            settings_edit_line: TextEditBuffer::new(),
            editing_settings: false,
            lifecycle_confirm: None,
            last_prune_preview: None,
            notice: None,
            last_error: None,
        }
    }

    /// Emits one-shot startup hydration effects (never re-emitted on resize).
    pub fn bootstrap(&mut self) -> Vec<Effect> {
        if self.bootstrapped {
            return Vec::new();
        }
        self.bootstrapped = true;
        let mut effects = vec![
            Effect::ListRuns { all: true },
            Effect::ListWorkflows,
            Effect::GetDaemonStatus,
            Effect::GetProviderStatus,
            Effect::GetMergeQueueStatus,
            Effect::ListInitiatives,
        ];
        match &self.initial_view {
            InitialView::Runs => {}
            InitialView::Run(id) | InitialView::Decide(id) => {
                effects.push(Effect::GetRun { run_id: id.clone() });
            }
        }
        effects
    }

    /// Returns visible runs filtered by Active/All and the live fuzzy filter in
    /// canonical visual order (`needs you`, `running`, `stopped`, `finished / closed`).
    #[must_use]
    pub fn visible_runs(&self) -> Vec<&RunView> {
        let base: Vec<&RunView> = ordered_runs(&self.runs)
            .into_iter()
            .filter(|r| {
                self.show_all_runs || !matches!(r.status, RunStatus::Finished | RunStatus::Closed)
            })
            .collect();
        let query = self.run_filter.as_str().trim();
        if query.is_empty() {
            return base;
        }
        let ranked = fuzzy_rank(query, &base, |r| {
            format!(
                "{} {} {} {}",
                r.id.as_str(),
                r.id.short_id(),
                r.workflow,
                r.request.as_deref().unwrap_or("")
            )
        });
        ranked
            .into_iter()
            .filter_map(|idx| base.get(idx).copied())
            .collect()
    }

    /// Returns the currently highlighted run in `Runs`, falling back to the first visible run.
    #[must_use]
    pub fn selected_run(&self) -> Option<&RunView> {
        let visible = self.visible_runs();
        if let Some(sel) = &self.selected_run_id {
            if let Some(found) = visible.iter().find(|r| &r.id == sel) {
                return Some(*found);
            }
        }
        visible.first().copied()
    }

    /// Returns the active [`ScopeConfigState`] for `scope`.
    #[must_use]
    pub fn config_state(&self, scope: SettingsScope) -> &ScopeConfigState {
        match scope {
            SettingsScope::Person => &self.person_config,
            SettingsScope::Project => &self.project_config,
            SettingsScope::Organization => &self.org_config,
        }
    }

    fn config_state_mut(&mut self, scope: SettingsScope) -> &mut ScopeConfigState {
        match scope {
            SettingsScope::Person => &mut self.person_config,
            SettingsScope::Project => &mut self.project_config,
            SettingsScope::Organization => &mut self.org_config,
        }
    }

    /// Handles terminal resize/reflow cleanly across every screen.
    pub fn on_resize(&mut self, cols: u16, rows: u16) {
        self.viewport = (cols, rows);
        if let Some(pr) = &mut self.plan_review {
            pr.on_resize(cols, rows);
        }
    }

    /// Updates terminal focus state (used to guard `PlanReview` confirmation commits).
    pub fn on_focus(&mut self, focused: bool) {
        self.terminal_focused = focused;
    }

    /// Prepares app state for POSIX shell suspension (`Ctrl+Z`): clears pending
    /// chords and disarms any armed confirmation while retaining drafts & selection.
    pub fn on_suspend(&mut self) {
        self.space_chord = false;
        self.pending_g_prefix = false;
        self.lifecycle_confirm = None;
        if let Some(pr) = &mut self.plan_review {
            pr.disarm_confirm(Some(
                "Suspended; re-arm confirmation after returning.".to_string(),
            ));
        }
    }

    /// Handles bracketed paste events strictly inside active text modes.
    pub fn handle_paste(&mut self, raw: &str) -> UpdateOutcome {
        if self.screen == ScreenId::PlanReview {
            if let Some(pr) = &mut self.plan_review {
                if let Some(draft) = &mut pr.note_draft {
                    draft.buffer.insert_paste(raw);
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(buf) = &mut pr.typing_question {
                    buf.insert_paste(raw);
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(confirm) = &mut pr.confirm {
                    confirm.answer_text.insert_paste(raw);
                    return UpdateOutcome::handled(Vec::new());
                }
            }
            return UpdateOutcome::ignored();
        }
        if self.filter_active {
            self.run_filter.insert_paste(raw);
            self.sync_selected_run_after_filter();
            return UpdateOutcome::handled(Vec::new());
        }
        if self.screen == ScreenId::StartForm && self.start_form.typing {
            match self.start_form.active_field() {
                StartField::Request => self.start_form.request.insert_paste(raw),
                StartField::Input(i) => {
                    if let Some(name) = self.start_form.custom_input_names().get(i) {
                        self.start_form
                            .inputs
                            .entry(name.clone())
                            .or_default()
                            .insert_paste(raw);
                    }
                }
                _ => {}
            }
            return UpdateOutcome::handled(Vec::new());
        }
        if self.steering {
            self.steer_input.insert_paste(raw);
            return UpdateOutcome::handled(Vec::new());
        }
        if self.editing_settings {
            self.settings_edit_line.insert_paste(raw);
            return UpdateOutcome::handled(Vec::new());
        }
        UpdateOutcome::ignored()
    }

    /// Handles optional SGR mouse scroll / selection events (never submitting decisions).
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> UpdateOutcome {
        match mouse.kind {
            MouseKind::ScrollUp => self.handle_key(KeyEvent::plain(KeyCode::Up), false),
            MouseKind::ScrollDown => self.handle_key(KeyEvent::plain(KeyCode::Down), false),
            _ => UpdateOutcome::ignored(),
        }
    }

    /// Handles one decoded terminal key event with explicit `is_repeat` flag.
    pub fn handle_key(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
        if key.is_ctrl_z() {
            self.on_suspend();
            return UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: None,
                suspend: true,
            };
        }

        if key.is_ctrl_c() {
            // Exit innermost modal/editor first, retaining drafts; exit base TUI with 130.
            if self.cancel_inner_overlay() {
                return UpdateOutcome::handled(Vec::new());
            }
            return UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: Some(TuiExit::Interrupted),
                suspend: false,
            };
        }

        // Lifecycle 2-step confirmation modal intercepts all keys first.
        if let Some(pending) = self.lifecycle_confirm.clone() {
            return match key.code {
                KeyCode::Enter => {
                    if is_repeat {
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if !self.terminal_focused {
                        self.notice = Some(
                            "Terminal unfocused; focus the window before confirming.".to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if self.viewport.0 < MIN_FULL_COLS || self.viewport.1 < MIN_FULL_ROWS {
                        self.notice = Some(
                            "Terminal too small; resize to at least 60x24 before confirming."
                                .to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if !self.connection.connected {
                        self.lifecycle_confirm = None;
                        self.notice = Some(
                            "Daemon offline; confirmation disarmed until connection recovers."
                                .to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    self.last_error = None;
                    self.lifecycle_confirm = None;
                    UpdateOutcome::handled(vec![pending.effect])
                }
                KeyCode::Esc | KeyCode::Char('n') => {
                    self.last_error = None;
                    self.lifecycle_confirm = None;
                    self.notice = Some("Action cancelled.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        let outcome = match self.screen {
            ScreenId::PlanReview => self.handle_plan_review_key(key, is_repeat),
            ScreenId::StartForm => self.handle_start_form_key(key),
            ScreenId::RunMap => self.handle_run_map_key(key),
            ScreenId::LiveSession => self.handle_live_session_key(key),
            ScreenId::Settings => self.handle_settings_key(key),
            ScreenId::Today => self.handle_today_key(key),
            ScreenId::Runs => self.handle_runs_key(key),
        };
        if outcome.handled {
            self.last_error = None;
        }
        outcome
    }

    fn cancel_inner_overlay(&mut self) -> bool {
        if self.lifecycle_confirm.take().is_some() {
            return true;
        }
        if self.space_chord {
            self.space_chord = false;
            return true;
        }
        if self.filter_active {
            self.filter_active = false;
            return true;
        }
        if self.steering {
            self.steering = false;
            return true;
        }
        if self.editing_settings {
            self.editing_settings = false;
            return true;
        }
        if self.screen == ScreenId::StartForm && self.start_form.typing {
            self.start_form.typing = false;
            return true;
        }
        if self.screen == ScreenId::PlanReview {
            if let Some(pr) = &mut self.plan_review {
                if pr.note_draft.is_some() {
                    pr.cancel_note_keep_draft();
                    return true;
                }
                if pr.typing_question.is_some() {
                    pr.revert_typed_question();
                    return true;
                }
                if pr.confirm.take().is_some() {
                    return true;
                }
            }
        }
        false
    }

    fn handle_today_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        match key.code {
            KeyCode::Char('q') => UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: Some(TuiExit::Normal),
                suspend: false,
            },
            KeyCode::Char('1') | KeyCode::Esc => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('2') => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Queue;
                UpdateOutcome::handled(vec![Effect::GetMergeQueueStatus])
            }
            KeyCode::Char('3') => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Initiatives;
                UpdateOutcome::handled(vec![Effect::ListInitiatives])
            }
            KeyCode::Char('S') => {
                self.navigate_to_settings();
                UpdateOutcome::handled(vec![
                    self.fetch_effect_for_settings_scope(self.settings_scope)
                ])
            }
            KeyCode::Char('d') | KeyCode::Enter => {
                if let Some(run) = self
                    .runs
                    .iter()
                    .find(|r| r.status == RunStatus::Waiting)
                    .cloned()
                {
                    return self.open_decision_for_run(&run);
                }
                self.screen = ScreenId::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('s') => self.open_start_form(),
            KeyCode::Char('r') => UpdateOutcome::handled(vec![
                Effect::ListRuns { all: true },
                Effect::GetMergeQueueStatus,
                Effect::ListInitiatives,
                Effect::GetDaemonStatus,
            ]),
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_runs_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.filter_active {
            return match key.code {
                KeyCode::Enter => {
                    self.filter_active = false;
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Esc => {
                    let prev = self.prior_filter_text.clone();
                    self.run_filter.set(prev);
                    self.filter_active = false;
                    self.sync_selected_run_after_filter();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.run_filter.clear();
                    self.sync_selected_run_after_filter();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    self.run_filter.backspace();
                    self.sync_selected_run_after_filter();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Left => {
                    self.run_filter.move_left();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Right => {
                    self.run_filter.move_right();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.run_filter.insert_char(c);
                    self.sync_selected_run_after_filter();
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        if self.space_chord {
            self.space_chord = false;
            return match key.code {
                KeyCode::Esc => UpdateOutcome::handled(Vec::new()),
                KeyCode::Char('m') => self.open_selected_run_map(),
                KeyCode::Char('v') => {
                    if let Some(run) = self.selected_run().cloned() {
                        if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                            self.active_run = Some(run.clone());
                            self.screen = ScreenId::LiveSession;
                            return UpdateOutcome::handled(vec![Effect::GetRun { run_id: run.id }]);
                        }
                    }
                    self.notice = Some("Live voice is only available for active runs.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char('p') => {
                    if let Some(run) = self.selected_run().cloned() {
                        if run.status == RunStatus::Waiting {
                            return self.open_decision_for_run(&run);
                        }
                    }
                    self.notice =
                        Some("Plan Review opens only for runs in waiting state.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char('P') => UpdateOutcome::handled(vec![Effect::PruneRuns {
                    include_finished: false,
                    dry_run: true,
                }]),
                KeyCode::Char('g') => {
                    if let Some(run) = self.selected_run().cloned() {
                        if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                            return UpdateOutcome::handled(vec![Effect::GrantRun {
                                run_id: run.id,
                                cap: "tokens".to_string(),
                                amount: DEFAULT_TOKEN_GRANT_AMOUNT,
                            }]);
                        }
                        self.notice =
                            Some("Cannot grant tokens to a finished or closed run.".to_string());
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                _ => {
                    self.notice = Some("Cancelled Space chord.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
            };
        }

        if self.pending_g_prefix {
            self.pending_g_prefix = false;
            if key.code == KeyCode::Char('g') {
                self.jump_work_edge(true);
                return UpdateOutcome::handled(self.preview_fetch_effects_for_selected());
            }
        }

        match key.code {
            KeyCode::Char('q') => UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: Some(TuiExit::Normal),
                suspend: false,
            },
            KeyCode::Char(' ') => {
                self.space_chord = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('t') => {
                self.screen = ScreenId::Today;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('1') => {
                self.work_tab = WorkTab::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('2') => {
                self.work_tab = WorkTab::Queue;
                UpdateOutcome::handled(vec![Effect::GetMergeQueueStatus])
            }
            KeyCode::Char('3') => {
                self.work_tab = WorkTab::Initiatives;
                UpdateOutcome::handled(vec![Effect::ListInitiatives])
            }
            KeyCode::Char('S') => {
                self.navigate_to_settings();
                UpdateOutcome::handled(vec![
                    self.fetch_effect_for_settings_scope(self.settings_scope)
                ])
            }
            KeyCode::Char('/') if self.work_tab == WorkTab::Runs => {
                self.prior_filter_text = self.run_filter.as_str().to_string();
                self.filter_active = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('a') if self.work_tab == WorkTab::Runs => {
                self.show_all_runs = !self.show_all_runs;
                self.sync_selected_run_after_filter();
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_work_cursor(1);
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_work_cursor(-1);
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('g') => {
                self.pending_g_prefix = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('G') => {
                self.jump_work_edge(false);
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('s') => self.open_start_form(),
            KeyCode::Enter => match self.work_tab {
                WorkTab::Runs => self.open_selected_run_map(),
                WorkTab::Queue => {
                    if let Some(item) = self
                        .merge_queue
                        .as_ref()
                        .and_then(|q| q.items.get(self.selected_queue_item))
                    {
                        if let Ok(run_id) = RunId::parse(&item.run_id) {
                            self.pending_open_run = Some(run_id.clone());
                            return UpdateOutcome::handled(vec![Effect::GetRun { run_id }]);
                        }
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                WorkTab::Initiatives => UpdateOutcome::handled(vec![Effect::ListInitiatives]),
            },
            KeyCode::Char('d') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if run.status == RunStatus::Waiting {
                        return self.open_decision_for_run(&run);
                    }
                    self.notice = Some("Selected run has no waiting decision.".to_string());
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('x') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                        return UpdateOutcome::handled(vec![Effect::StopRun { run_id: run.id }]);
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if run.status == RunStatus::Stopped {
                        return UpdateOutcome::handled(vec![Effect::ResumeRun {
                            run_id: run.id,
                            runner: self.runner_override.clone(),
                        }]);
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('y') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                        return UpdateOutcome::handled(vec![Effect::SyncRun { run_id: run.id }]);
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('c') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                        self.lifecycle_confirm = Some(LifecycleConfirm {
                            title: format!("Close run {}", run.id.short_id()),
                            consequence: format!(
                                "Closes {} ({}) and removes its worktree and local branch. Enter confirms, Esc cancels.",
                                run.id.as_str(),
                                run.workflow
                            ),
                            effect: Effect::CloseRun { run_id: run.id },
                        });
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('D') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                        self.notice = Some("Stop run before deleting.".to_string());
                        return UpdateOutcome::handled(Vec::new());
                    }
                    let force = run.status == RunStatus::Stopped;
                    let warn = if force {
                        " Stopped run requires force deletion."
                    } else {
                        ""
                    };
                    self.lifecycle_confirm = Some(LifecycleConfirm {
                        title: format!("Delete run {}", run.id.short_id()),
                        consequence: format!(
                            "Permanently deletes {} ({}).{warn} Enter confirms, Esc cancels.",
                            run.id.as_str(),
                            run.workflow
                        ),
                        effect: Effect::DeleteRun {
                            run_id: run.id,
                            force,
                        },
                    });
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('p') if self.work_tab == WorkTab::Queue => {
                if let Some(item) = self
                    .merge_queue
                    .as_ref()
                    .and_then(|q| q.items.get(self.selected_queue_item))
                {
                    return UpdateOutcome::handled(vec![Effect::MergeQueuePause {
                        item_id: item.item_id.clone(),
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if self.work_tab == WorkTab::Queue => {
                if let Some(item) = self
                    .merge_queue
                    .as_ref()
                    .and_then(|q| q.items.get(self.selected_queue_item))
                {
                    return UpdateOutcome::handled(vec![Effect::MergeQueueResume {
                        item_id: item.item_id.clone(),
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('e') if self.work_tab == WorkTab::Queue => {
                if let Some(item) = self
                    .merge_queue
                    .as_ref()
                    .and_then(|q| q.items.get(self.selected_queue_item))
                {
                    self.lifecycle_confirm = Some(LifecycleConfirm {
                        title: format!("Evict queue item {}", item.item_id),
                        consequence: format!(
                            "Evicts PR #{} ({}) from the merge queue. Enter confirms, Esc cancels.",
                            item.pr_number, item.branch_name
                        ),
                        effect: Effect::MergeQueueEvict {
                            item_id: item.item_id.clone(),
                        },
                    });
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('p') if self.work_tab == WorkTab::Initiatives => {
                if let Some(init) = self.initiatives.get(self.selected_initiative) {
                    return UpdateOutcome::handled(vec![Effect::InitiativePause {
                        id: init.id.clone(),
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if self.work_tab == WorkTab::Initiatives => {
                if let Some(init) = self.initiatives.get(self.selected_initiative) {
                    return UpdateOutcome::handled(vec![Effect::InitiativeResume {
                        id: init.id.clone(),
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => UpdateOutcome::handled(vec![
                Effect::ListRuns { all: true },
                Effect::GetMergeQueueStatus,
                Effect::ListInitiatives,
                Effect::GetDaemonStatus,
            ]),
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_start_form_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.start_form.typing {
            return match key.code {
                KeyCode::Enter | KeyCode::Esc => {
                    self.start_form.typing = false;
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    match self.start_form.active_field() {
                        StartField::Request => self.start_form.request.backspace(),
                        StartField::Input(i) => {
                            if let Some(name) = self.start_form.custom_input_names().get(i) {
                                self.start_form
                                    .inputs
                                    .entry(name.clone())
                                    .or_default()
                                    .backspace();
                            }
                        }
                        _ => {}
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    match self.start_form.active_field() {
                        StartField::Request => self.start_form.request.insert_char(c),
                        StartField::Input(i) => {
                            if let Some(name) = self.start_form.custom_input_names().get(i) {
                                self.start_form
                                    .inputs
                                    .entry(name.clone())
                                    .or_default()
                                    .insert_char(c);
                            }
                        }
                        _ => {}
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        let fields = self.start_form_fields();
        let cur_idx = fields
            .iter()
            .position(|f| *f == self.start_form.active_field())
            .unwrap_or(0);

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.screen = ScreenId::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                if !fields.is_empty() {
                    let next = (cur_idx + 1) % fields.len();
                    self.start_form.focus = fields.get(next).copied();
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::BackTab => {
                if !fields.is_empty() {
                    let prev = if cur_idx == 0 {
                        fields.len() - 1
                    } else {
                        cur_idx - 1
                    };
                    self.start_form.focus = fields.get(prev).copied();
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('i') => {
                match self.start_form.active_field() {
                    StartField::Input(_) => {}
                    _ => self.start_form.focus = Some(StartField::Request),
                }
                self.start_form.typing = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('g') => {
                let gate_idx = match self.start_form.active_field() {
                    StartField::Gate(i) => i,
                    _ => 0,
                };
                self.start_form.cycle_gate(gate_idx, true);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Right | KeyCode::Char(' ') => {
                match self.start_form.active_field() {
                    StartField::Workflow => self.step_start_workflow(1),
                    StartField::Gate(i) => {
                        self.start_form.cycle_gate(i, true);
                        UpdateOutcome::handled(Vec::new())
                    }
                    _ => {
                        if !fields.is_empty() {
                            let next = (cur_idx + 1) % fields.len();
                            self.start_form.focus = fields.get(next).copied();
                        }
                        UpdateOutcome::handled(Vec::new())
                    }
                }
            }
            KeyCode::Char('k') | KeyCode::Up | KeyCode::Left => {
                match self.start_form.active_field() {
                    StartField::Workflow => self.step_start_workflow(-1),
                    StartField::Gate(i) => {
                        self.start_form.cycle_gate(i, false);
                        UpdateOutcome::handled(Vec::new())
                    }
                    _ => {
                        if !fields.is_empty() {
                            let prev = if cur_idx == 0 {
                                fields.len() - 1
                            } else {
                                cur_idx - 1
                            };
                            self.start_form.focus = fields.get(prev).copied();
                        }
                        UpdateOutcome::handled(Vec::new())
                    }
                }
            }
            KeyCode::Enter => {
                let Some(wf) = self.workflows.get(self.start_form.selected_workflow) else {
                    self.notice = Some("No workflow available to start.".to_string());
                    return UpdateOutcome::handled(Vec::new());
                };
                let req_text = self.start_form.request.as_str().trim().to_string();
                let request = (!req_text.is_empty()).then_some(req_text);
                let mut gates = BTreeMap::new();
                for (k, v) in &self.start_form.selected_gates {
                    if let Some(opt) = v {
                        gates.insert(k.clone(), opt.clone());
                    }
                }
                let mut inputs = BTreeMap::new();
                for (k, buf) in &self.start_form.inputs {
                    let v = buf.as_str().trim();
                    if !v.is_empty() {
                        inputs.insert(k.clone(), v.to_string());
                    }
                }
                UpdateOutcome::handled(vec![Effect::StartRun {
                    workflow: wf.name.clone(),
                    request,
                    gates,
                    inputs,
                }])
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_run_map_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.steering {
            return self.handle_steer_input_key(key);
        }
        let Some(run) = self.active_run.clone() else {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'h')) {
                self.screen = ScreenId::Runs;
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                return UpdateOutcome::handled(Vec::new());
            }
            return UpdateOutcome::ignored();
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'h') => {
                self.screen = ScreenId::Runs;
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                self.run_detail_tab = self.run_detail_tab.next();
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('1') => {
                self.run_detail_tab = RunDetailTab::Dag;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('2') => {
                self.run_detail_tab = RunDetailTab::Voice;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('3') => {
                self.run_detail_tab = RunDetailTab::Receipt;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('4') => {
                self.run_detail_tab = RunDetailTab::Events;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !run.route.nodes.is_empty() {
                    self.selected_node =
                        (self.selected_node + 1).min(run.route.nodes.len().saturating_sub(1));
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_node = self.selected_node.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') => self.open_decision_for_run(&run),
            KeyCode::Char('v') => {
                self.screen = ScreenId::LiveSession;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('m') => {
                self.steering = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('!') => {
                UpdateOutcome::handled(vec![Effect::InterruptSession { run_id: run.id }])
            }
            KeyCode::Char('o') => {
                let ids = self.available_runner_overrides();
                self.runner_override = match (&self.runner_override, ids.is_empty()) {
                    (_, true) => None,
                    (None, false) => ids.first().cloned(),
                    (Some(cur), false) => ids
                        .iter()
                        .position(|id| id == cur)
                        .and_then(|idx| ids.get(idx + 1).cloned()),
                };
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') => {
                if run.status == RunStatus::Stopped {
                    UpdateOutcome::handled(vec![Effect::ResumeRun {
                        run_id: run.id,
                        runner: self.runner_override.clone(),
                    }])
                } else {
                    self.notice = Some("Only stopped runs can be resumed.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('g') => {
                if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                    UpdateOutcome::handled(vec![Effect::GrantRun {
                        run_id: run.id,
                        cap: "tokens".to_string(),
                        amount: DEFAULT_TOKEN_GRANT_AMOUNT,
                    }])
                } else {
                    self.notice =
                        Some("Cannot grant tokens to a finished or closed run.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('y') => {
                if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                    UpdateOutcome::handled(vec![Effect::SyncRun { run_id: run.id }])
                } else {
                    self.notice = Some("Cannot sync a finished or closed run.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('x') => {
                if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                    UpdateOutcome::handled(vec![Effect::StopRun { run_id: run.id }])
                } else {
                    self.notice = Some("Only active runs can be stopped.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('c') => {
                if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                    self.lifecycle_confirm = Some(LifecycleConfirm {
                        title: format!("Close run {}", run.id.short_id()),
                        consequence: format!(
                            "Closes {} ({}) and cleans up its worktree and branch. Enter confirms, Esc cancels.",
                            run.id.as_str(),
                            run.workflow
                        ),
                        effect: Effect::CloseRun { run_id: run.id },
                    });
                } else {
                    self.notice = Some("Run is already finished or closed.".to_string());
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => UpdateOutcome::handled(vec![
                Effect::GetRun {
                    run_id: run.id.clone(),
                },
                Effect::GetWorkflowGraph {
                    workflow: run.workflow.clone(),
                    run_id: Some(run.id),
                },
            ]),
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_live_session_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.steering {
            return self.handle_steer_input_key(key);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'h') => {
                self.screen = ScreenId::RunMap;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('m') => {
                self.steering = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('!') => {
                if let Some(run) = &self.active_run {
                    return UpdateOutcome::handled(vec![Effect::InterruptSession {
                        run_id: run.id.clone(),
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.voice_tailing = false;
                self.voice_scroll = self.voice_scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.voice_scroll = self
                    .voice_scroll
                    .saturating_add(1)
                    .min(self.voice.len().saturating_sub(1));
                if self.voice_scroll + 1 >= self.voice.len() {
                    self.voice_tailing = true;
                    self.voice_unread_below = 0;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.voice_tailing = true;
                self.voice_unread_below = 0;
                self.voice_scroll = self.voice.len().saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_steer_input_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        match key.code {
            KeyCode::Esc => {
                self.steering = false;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Enter => {
                self.steering = false;
                let text = self.steer_input.as_str().trim().to_string();
                self.steer_input.clear();
                if text.is_empty() {
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(run) = &self.active_run {
                    return UpdateOutcome::handled(vec![Effect::SteerSession {
                        run_id: run.id.clone(),
                        text,
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Backspace => {
                self.steer_input.backspace();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.steer_input.insert_char(c);
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::handled(Vec::new()),
        }
    }

    fn handle_plan_review_key(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
        let terminal_focused = self.terminal_focused;
        let connected = self.connection.connected;

        let Some(pr) = &mut self.plan_review else {
            self.screen = ScreenId::RunMap;
            return UpdateOutcome::handled(Vec::new());
        };

        // 1. Inline note composer captures keys first.
        if pr.note_draft.is_some() {
            return match key.code {
                KeyCode::Esc => {
                    pr.cancel_note_keep_draft();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter => {
                    let effects = pr.submit_note().into_iter().collect();
                    UpdateOutcome::handled(effects)
                }
                KeyCode::Up => {
                    pr.step_note_target(-1);
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Down => {
                    pr.step_note_target(1);
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Tab => {
                    pr.stretch_note_span(1);
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::BackTab => {
                    pr.stretch_note_span(-1);
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Left => {
                    if let Some(draft) = &mut pr.note_draft {
                        draft.buffer.move_left();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Right => {
                    if let Some(draft) = &mut pr.note_draft {
                        draft.buffer.move_right();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    if let Some(draft) = &mut pr.note_draft {
                        draft.buffer.backspace();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(draft) = &mut pr.note_draft {
                        draft.buffer.insert_char(c);
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        // 2. Inline text question answer editor captures keys next.
        if pr.typing_question.is_some() {
            return match key.code {
                KeyCode::Enter => {
                    pr.commit_typed_question();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Esc => {
                    pr.revert_typed_question();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    if let Some(buf) = &mut pr.typing_question {
                        buf.backspace();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Left => {
                    if let Some(buf) = &mut pr.typing_question {
                        buf.move_left();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Right => {
                    if let Some(buf) = &mut pr.typing_question {
                        buf.move_right();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(buf) = &mut pr.typing_question {
                        buf.insert_char(c);
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        // 3. Armed 2-step CONFIRM footer captures confirmation, scrolling, and optional adjustment text.
        if pr.confirm.is_some() {
            return match key.code {
                KeyCode::Esc => {
                    pr.disarm_confirm(None);
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter => {
                    let effects = pr
                        .commit_confirm(is_repeat, terminal_focused, connected)
                        .into_iter()
                        .collect();
                    UpdateOutcome::handled(effects)
                }
                KeyCode::Down => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.scroll_down();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Up => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.scroll_up();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char('j')
                    if pr
                        .confirm
                        .as_ref()
                        .is_some_and(|c| c.remaining_lines() > 0 && c.answer_text.is_empty()) =>
                {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.scroll_down();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char('k')
                    if pr
                        .confirm
                        .as_ref()
                        .is_some_and(|c| c.footer_scroll > 0 && c.answer_text.is_empty()) =>
                {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.scroll_up();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.answer_text.backspace();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.answer_text.insert_char(c);
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        // 4. Normal Plan Review navigation, visual range, horizontal diff pan, questions, and decision bar.
        let in_questions = pr.active_place_kind() == PlanPlaceKind::Questions;
        match key.code {
            KeyCode::Esc => {
                if pr.visual_anchor.is_some() {
                    pr.clear_visual_selection();
                    UpdateOutcome::handled(Vec::new())
                } else {
                    self.screen = ScreenId::RunMap;
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('q') => {
                self.screen = ScreenId::RunMap;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                pr.next_place();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::BackTab => {
                pr.prev_place();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(']') => {
                pr.next_place();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('[') => {
                pr.prev_place();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('f') => {
                pr.jump_to_place(PlanPlaceKind::Findings);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('b') => {
                pr.jump_to_place(PlanPlaceKind::TheChange);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('p') => {
                pr.toggle_proof();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('v') => {
                pr.toggle_visual_selection();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('h') => {
                pr.pan_left();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('l') => {
                pr.pan_right();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Left if key.modifiers.contains(KeyModifiers::ALT) => {
                pr.pan_left();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
                pr.pan_right();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('0') => {
                pr.horizontal_pan = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if in_questions {
                    let count = pr
                        .decision
                        .questions
                        .as_ref()
                        .map_or(0, |q| q.questions.len());
                    if count > 0 {
                        pr.selected_question = (pr.selected_question + 1).min(count - 1);
                        pr.choice_page = 0;
                    }
                } else {
                    pr.move_target_cursor(1);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if in_questions {
                    pr.selected_question = pr.selected_question.saturating_sub(1);
                    pr.choice_page = 0;
                } else {
                    pr.move_target_cursor(-1);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('>') if in_questions && pr.step_choice_page(1) => {
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('<') if in_questions && pr.step_choice_page(-1) => {
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') if in_questions => {
                pr.focus_decision_bar = !pr.focus_decision_bar;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('y') if in_questions && pr.set_bool_question(true) => {
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('n') if in_questions && pr.set_bool_question(false) => {
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('a') | KeyCode::Char(' ') if in_questions => {
                pr.toggle_or_edit_active_question();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('n') => {
                pr.begin_note();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(d @ '1'..='9') => {
                let digit = usize::from(u8::try_from(d).unwrap_or(b'1') - b'0');
                if in_questions && !pr.focus_decision_bar && pr.active_question_is_choice() {
                    if !pr.select_choice_digit(digit) {
                        pr.validation_error = Some(format!(
                            "Choice {digit} is out of range for this question (press d to switch digits to decision options)."
                        ));
                    }
                    return UpdateOutcome::handled(Vec::new());
                }
                pr.arm_option(digit);
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_settings_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.editing_settings {
            return match key.code {
                KeyCode::Esc => {
                    self.editing_settings = false;
                    self.settings_edit_line.clear();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter => {
                    self.editing_settings = false;
                    let line = self.settings_edit_line.as_str().to_string();
                    self.settings_edit_line.clear();
                    let scope = self.settings_scope;
                    let cfg = self.config_state_mut(scope);
                    if !cfg.source.is_empty() && !cfg.source.ends_with('\n') {
                        cfg.source.push('\n');
                    }
                    cfg.source.push_str(&line);
                    cfg.source.push('\n');
                    cfg.dirty = true;
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    self.settings_edit_line.backspace();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.settings_edit_line.insert_char(c);
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.screen = ScreenId::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                self.settings_scope = self.settings_scope.next();
                let scope = self.settings_scope;
                let effects = if self.config_state(scope).loaded {
                    Vec::new()
                } else {
                    vec![self.fetch_effect_for_settings_scope(scope)]
                };
                UpdateOutcome::handled(effects)
            }
            KeyCode::Char('i') => {
                let scope = self.settings_scope;
                if scope == SettingsScope::Organization {
                    self.notice = Some("Organization policy is read-only in Settings.".to_string());
                    return UpdateOutcome::handled(Vec::new());
                }
                if !self.config_state(scope).loaded {
                    return UpdateOutcome::handled(vec![
                        self.fetch_effect_for_settings_scope(scope)
                    ]);
                }
                self.editing_settings = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('w') => {
                let scope = self.settings_scope;
                if scope == SettingsScope::Organization {
                    self.notice = Some("Organization policy is read-only in Settings.".to_string());
                    return UpdateOutcome::handled(Vec::new());
                }
                let cfg = self.config_state(scope);
                if !cfg.loaded {
                    return UpdateOutcome::handled(vec![
                        self.fetch_effect_for_settings_scope(scope)
                    ]);
                }
                let source = if cfg.source.trim().is_empty() {
                    "version: 1\n".to_string()
                } else {
                    cfg.source.clone()
                };
                let expected_revision = cfg.revision.clone();
                UpdateOutcome::handled(vec![Effect::SaveConfig {
                    scope,
                    source,
                    expected_revision,
                }])
            }
            KeyCode::Char('r') => UpdateOutcome::handled(vec![
                self.fetch_effect_for_settings_scope(self.settings_scope)
            ]),
            _ => UpdateOutcome::ignored(),
        }
    }

    /// Applies one daemon [`News`] response or live push event, returning any follow-up effects.
    pub fn apply_news(&mut self, news: News) -> Vec<Effect> {
        let mut effects = Vec::new();
        match news {
            News::RunsLoaded(runs) => {
                self.connection.connected = true;
                self.connection.resyncing = false;
                self.last_error = None;
                let mut existing_by_id: BTreeMap<RunId, RunView> =
                    self.runs.drain(..).map(|r| (r.id.clone(), r)).collect();
                let mut merged = Vec::with_capacity(runs.len());
                for incoming in runs {
                    self.connection.last_revision =
                        self.connection.last_revision.max(incoming.revision);
                    match existing_by_id.remove(&incoming.id) {
                        Some(prev) if prev.revision > incoming.revision => merged.push(prev),
                        _ => merged.push(incoming),
                    }
                }
                self.runs = merged;
                self.sync_selected_run_after_filter();
                effects.extend(self.preview_fetch_effects_for_selected());
            }
            News::WorkflowsLoaded(wfs) => {
                self.workflows = wfs;
                if let Some(first) = self.workflows.first() {
                    let name = first.name.clone();
                    effects.push(Effect::GetWorkflow { name: name.clone() });
                    effects.push(Effect::GetWorkflowGraph {
                        workflow: name,
                        run_id: None,
                    });
                }
            }
            News::WorkflowLoaded(wf) => {
                self.start_form.workflow_detail = Some(wf);
            }
            News::WorkflowGraphLoaded { run_id, graph } => {
                if let Some(rid) = run_id {
                    self.run_graphs.insert(rid, graph);
                } else {
                    self.workflow_graphs.insert(graph.workflow.clone(), graph);
                }
            }
            News::RunStarted(run) => {
                self.upsert_run(run.clone());
                self.selected_run_id = Some(run.id.clone());
                self.active_run = Some(run.clone());
                self.screen = ScreenId::RunMap;
                self.selected_node = 0;
                self.voice.clear();
                self.voice_scroll = 0;
                self.voice_tailing = true;
                self.voice_unread_below = 0;
                effects.push(Effect::GetWorkflowGraph {
                    workflow: run.workflow.clone(),
                    run_id: Some(run.id),
                });
            }
            News::RunLoaded(run) => {
                let run_id = run.id.clone();
                self.upsert_run(run.clone());
                if self.pending_open_run.as_ref() == Some(&run_id) {
                    self.pending_open_run = None;
                    self.active_run = Some(run.clone());
                    self.screen = ScreenId::RunMap;
                    self.selected_node = 0;
                    self.voice.clear();
                    effects.push(Effect::GetWorkflowGraph {
                        workflow: run.workflow.clone(),
                        run_id: Some(run_id.clone()),
                    });
                } else if self.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                    self.active_run = Some(run.clone());
                    self.clamp_selected_node();
                }

                if self.pending_open_decision_run.as_ref() == Some(&run_id) {
                    self.pending_open_decision_run = None;
                    if let Some(dec) = run.decisions.iter().find(|d| d.open) {
                        self.pending_open_decision = Some(dec.id.clone());
                        effects.push(Effect::GetDecision {
                            run_id: run_id.clone(),
                            decision_id: dec.id.clone(),
                        });
                    } else {
                        self.notice = Some("No open decision on this run.".to_string());
                    }
                }
            }
            News::RunUpdated(run) => {
                let run_id = run.id.clone();
                let rev = run.revision;
                if self.upsert_run(run.clone()) {
                    if self.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                        self.active_run = Some(run.clone());
                        self.clamp_selected_node();
                        effects.push(Effect::GetWorkflowGraph {
                            workflow: run.workflow.clone(),
                            run_id: Some(run_id.clone()),
                        });
                    }
                    // Immediately disarm any armed CONFIRM whenever the run's review revision advances
                    // or the open decision changes, while keeping passage-keyed note drafts intact.
                    if let Some(pr) = &mut self.plan_review {
                        if pr.decision.run == run_id {
                            let same_open = run
                                .decisions
                                .iter()
                                .any(|d| d.id == pr.decision.id && d.open);
                            if !same_open || rev > pr.review_rev {
                                if pr.confirm.is_some() {
                                    pr.disarm_confirm(Some(
                                        "Review changed since confirmation was armed; review again before confirming."
                                            .to_string(),
                                    ));
                                }
                                effects.push(Effect::GetDecision {
                                    run_id: run_id.clone(),
                                    decision_id: pr.decision.id.clone(),
                                });
                            }
                        }
                    }
                }
            }
            News::RunDeleted(run_id) => {
                self.runs.retain(|r| r.id != run_id);
                self.run_graphs.remove(&run_id);
                if self.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                    self.active_run = None;
                    if matches!(
                        self.screen,
                        ScreenId::RunMap | ScreenId::LiveSession | ScreenId::PlanReview
                    ) {
                        self.screen = ScreenId::Runs;
                    }
                }
                self.sync_selected_run_after_filter();
                self.notice = Some(format!("Deleted run {}.", run_id.short_id()));
            }
            News::PruneCompleted(res) => {
                if res.dry_run {
                    let count = res.deleted_runs.len();
                    self.last_prune_preview = Some(res);
                    if count == 0 {
                        self.notice = Some("Prune preview: 0 eligible runs.".to_string());
                    } else {
                        self.lifecycle_confirm = Some(LifecycleConfirm {
                            title: format!("Prune {count} closed runs"),
                            consequence: format!(
                                "Prune preview found {count} eligible runs. Press Enter to apply prune, Esc to cancel."
                            ),
                            effect: Effect::PruneRuns {
                                include_finished: false,
                                dry_run: false,
                            },
                        });
                    }
                } else {
                    self.last_prune_preview = None;
                    self.notice = Some(format!("Pruned {} runs.", res.deleted_runs.len()));
                    effects.push(Effect::ListRuns { all: true });
                }
            }
            News::RunReceiptLoaded { run_id, receipt } => {
                self.active_receipt = Some((run_id, receipt));
            }
            News::RunEventsLoaded { run_id, events } => {
                self.active_events = Some((run_id, events));
            }
            News::DecisionLoaded(dec) => {
                let run_rev = self.run_revision_for(&dec.run);
                let explicitly_requested = self.pending_open_decision.as_ref() == Some(&dec.id);
                if explicitly_requested {
                    self.pending_open_decision = None;
                }
                // Never let a background decision for a different run clobber active PlanReview,
                // and never yank the operator onto PlanReview unless explicitly requested!
                if let Some(existing) = &mut self.plan_review {
                    if self.screen == ScreenId::PlanReview
                        && !explicitly_requested
                        && existing.decision.run != dec.run
                    {
                        return effects;
                    }
                    if existing.decision.id == dec.id {
                        let rev = run_rev.unwrap_or(existing.review_rev);
                        existing.refresh_preserving_draft(dec, rev);
                        if explicitly_requested {
                            self.screen = ScreenId::PlanReview;
                        }
                        return effects;
                    }
                }
                if !explicitly_requested && self.screen != ScreenId::PlanReview {
                    return effects;
                }
                if self.active_run.is_none() {
                    if let Some(found) = self.runs.iter().find(|r| r.id == dec.run).cloned() {
                        self.active_run = Some(found);
                    }
                }
                let rev = run_rev.unwrap_or(1);
                self.plan_review = Some(PlanReviewState::new(dec, rev, self.viewport));
                self.screen = ScreenId::PlanReview;
            }
            News::NoteSaved(dec) => {
                let run_rev = self.run_revision_for(&dec.run);
                if let Some(pr) = &mut self.plan_review {
                    if pr.decision.id == dec.id {
                        let rev = run_rev.unwrap_or(pr.review_rev);
                        pr.apply_note_saved(dec, rev);
                        self.notice = Some("Note saved.".to_string());
                        return effects;
                    }
                }
                let rev = run_rev.unwrap_or(1);
                self.plan_review = Some(PlanReviewState::new(dec, rev, self.viewport));
            }
            News::DecisionResolved(run) => {
                self.last_error = None;
                self.upsert_run(run.clone());
                self.active_run = Some(run);
                self.plan_review = None;
                self.screen = ScreenId::RunMap;
                self.notice = Some("Decision recorded.".to_string());
            }
            News::DecisionRequested {
                run_id,
                revision,
                decision_id,
            } => {
                self.connection.last_revision = self.connection.last_revision.max(revision);
                if let Some(pr) = &mut self.plan_review {
                    if pr.decision.run == run_id {
                        let same_id = decision_id.as_ref() == Some(&pr.decision.id);
                        if !same_id || revision > pr.review_rev {
                            let reason = if decision_id.is_none() {
                                "Gate resolved externally; review is now read-only."
                            } else {
                                "Review changed since confirmation was armed; review again before confirming."
                            };
                            if pr.confirm.is_some() {
                                pr.disarm_confirm(Some(reason.to_string()));
                            }
                            effects.push(Effect::GetDecision {
                                run_id: run_id.clone(),
                                decision_id: pr.decision.id.clone(),
                            });
                        }
                    }
                }
            }
            News::VoiceReceived(msg) => {
                if self.active_run.as_ref().is_some_and(|r| r.id == msg.run_id) {
                    if self.voice.len() >= MAX_VOICE_LINES {
                        self.voice.pop_front();
                    }
                    self.voice.push_back(msg);
                    if self.voice_tailing {
                        self.voice_scroll = self.voice.len().saturating_sub(1);
                    } else {
                        self.voice_unread_below = self.voice_unread_below.saturating_add(1);
                    }
                }
            }
            News::SessionSteered => {
                self.notice = Some("Steering message queued.".to_string());
            }
            News::SessionInterrupted => {
                self.notice = Some("Interrupt sent to live session.".to_string());
            }
            News::DaemonStatus(status) => {
                self.daemon_status = Some(status);
            }
            News::ProvidersLoaded(providers) => {
                self.providers = providers;
            }
            News::MergeQueueLoaded(mq) => {
                self.merge_queue = Some(mq);
                if let Some(q) = &self.merge_queue {
                    if !q.items.is_empty() {
                        self.selected_queue_item = self.selected_queue_item.min(q.items.len() - 1);
                    } else {
                        self.selected_queue_item = 0;
                    }
                }
            }
            News::MergeQueueActionDone => {
                effects.push(Effect::GetMergeQueueStatus);
            }
            News::InitiativesLoaded(inits) => {
                self.initiatives = inits;
                if !self.initiatives.is_empty() {
                    self.selected_initiative =
                        self.selected_initiative.min(self.initiatives.len() - 1);
                } else {
                    self.selected_initiative = 0;
                }
            }
            News::InitiativeUpdated(init) => {
                if let Some(slot) = self.initiatives.iter_mut().find(|i| i.id == init.id) {
                    *slot = init;
                } else {
                    self.initiatives.push(init);
                }
            }
            News::InitiativesChanged => {
                effects.push(Effect::ListInitiatives);
            }
            News::ConfigLoaded {
                scope,
                source,
                revision,
            } => {
                let target_scope = scope.unwrap_or(self.settings_scope);
                let cfg = self.config_state_mut(target_scope);
                cfg.loaded = true;
                cfg.revision = revision;
                if !cfg.dirty {
                    cfg.source = source;
                }
            }
            News::PolicyStatusLoaded(policy_status) => {
                let summary = serde_json::to_string_pretty(&policy_status)
                    .unwrap_or_else(|_| format!("active: {}", policy_status.active));
                self.org_config.loaded = true;
                self.org_config.dirty = false;
                self.org_config.revision = policy_status.key_id.clone();
                self.org_config.source = summary;
            }
            News::ConfigSaved { scope } => {
                self.last_error = None;
                let cfg = self.config_state_mut(scope);
                cfg.dirty = false;
                self.notice = Some(format!("Saved {} configuration.", scope.as_str()));
                effects.push(Effect::GetConfig {
                    scope: Some(scope.as_str().to_string()),
                });
            }
            News::ConnectionChanged {
                connected,
                resyncing,
                detail,
            } => {
                self.connection.connected = connected;
                self.connection.resyncing = resyncing;
                self.connection.detail = detail;
                if !connected {
                    self.lifecycle_confirm = None;
                    if let Some(pr) = &mut self.plan_review {
                        pr.disarm_confirm(Some(
                            "Daemon disconnected; confirmation disarmed.".to_string(),
                        ));
                    }
                }
            }
            News::StaleRevisionIgnored {
                run_id,
                seen,
                incoming,
            } => {
                self.connection.stale_notice = Some(format!(
                    "Ignored stale update for {} (rev {incoming} < {seen}).",
                    run_id.short_id()
                ));
            }
            News::Error(err) => {
                self.last_error = Some(err);
            }
        }
        effects
    }

    /// Upserts `run` respecting monotonic revision order; returns `false` and
    /// records a stale-revision notice if an older revision arrives.
    fn upsert_run(&mut self, run: RunView) -> bool {
        self.connection.last_revision = self.connection.last_revision.max(run.revision);
        if let Some(slot) = self.runs.iter_mut().find(|r| r.id == run.id) {
            if run.revision < slot.revision {
                self.connection.stale_notice = Some(format!(
                    "Ignored stale snapshot for {} (rev {} < {}).",
                    run.id.short_id(),
                    run.revision,
                    slot.revision
                ));
                return false;
            }
            *slot = run;
        } else {
            self.runs.push(run);
        }
        self.connection.stale_notice = None;
        self.sync_selected_run_after_filter();
        true
    }

    fn run_revision_for(&self, run_id: &RunId) -> Option<u64> {
        self.runs
            .iter()
            .find(|r| &r.id == run_id)
            .map(|r| r.revision)
            .or_else(|| {
                self.active_run
                    .as_ref()
                    .filter(|r| &r.id == run_id)
                    .map(|r| r.revision)
            })
    }

    fn sync_selected_run_after_filter(&mut self) {
        let visible = self.visible_runs();
        if visible.is_empty() {
            self.selected_run_id = None;
            return;
        }
        if let Some(sel) = &self.selected_run_id {
            if visible.iter().any(|r| &r.id == sel) {
                return;
            }
        }
        self.selected_run_id = visible.first().map(|r| r.id.clone());
    }

    fn move_work_cursor(&mut self, delta: isize) {
        match self.work_tab {
            WorkTab::Runs => {
                let visible = self.visible_runs();
                if visible.is_empty() {
                    self.selected_run_id = None;
                    return;
                }
                let cur = self
                    .selected_run_id
                    .as_ref()
                    .and_then(|id| visible.iter().position(|r| &r.id == id))
                    .unwrap_or(0);
                let next = if delta >= 0 {
                    cur.saturating_add(usize::try_from(delta).unwrap_or(0))
                        .min(visible.len() - 1)
                } else {
                    cur.saturating_sub(usize::try_from(-delta).unwrap_or(0))
                };
                self.selected_run_id = visible.get(next).map(|r| r.id.clone());
            }
            WorkTab::Queue => {
                let len = self.merge_queue.as_ref().map_or(0, |q| q.items.len());
                if len > 0 {
                    self.selected_queue_item = if delta >= 0 {
                        self.selected_queue_item
                            .saturating_add(usize::try_from(delta).unwrap_or(0))
                            .min(len - 1)
                    } else {
                        self.selected_queue_item
                            .saturating_sub(usize::try_from(-delta).unwrap_or(0))
                    };
                }
            }
            WorkTab::Initiatives => {
                let len = self.initiatives.len();
                if len > 0 {
                    self.selected_initiative = if delta >= 0 {
                        self.selected_initiative
                            .saturating_add(usize::try_from(delta).unwrap_or(0))
                            .min(len - 1)
                    } else {
                        self.selected_initiative
                            .saturating_sub(usize::try_from(-delta).unwrap_or(0))
                    };
                }
            }
        }
    }

    fn jump_work_edge(&mut self, top: bool) {
        match self.work_tab {
            WorkTab::Runs => {
                let visible = self.visible_runs();
                self.selected_run_id = if top {
                    visible.first().map(|r| r.id.clone())
                } else {
                    visible.last().map(|r| r.id.clone())
                };
            }
            WorkTab::Queue => {
                let len = self.merge_queue.as_ref().map_or(0, |q| q.items.len());
                self.selected_queue_item = if top { 0 } else { len.saturating_sub(1) };
            }
            WorkTab::Initiatives => {
                self.selected_initiative = if top {
                    0
                } else {
                    self.initiatives.len().saturating_sub(1)
                };
            }
        }
    }

    fn preview_fetch_effects_for_selected(&self) -> Vec<Effect> {
        if self.work_tab != WorkTab::Runs {
            return Vec::new();
        }
        let Some(run) = self.selected_run() else {
            return Vec::new();
        };
        if self.run_graphs.contains_key(&run.id) {
            return Vec::new();
        }
        vec![Effect::GetWorkflowGraph {
            workflow: run.workflow.clone(),
            run_id: Some(run.id.clone()),
        }]
    }

    fn open_selected_run_map(&mut self) -> UpdateOutcome {
        let Some(run) = self.selected_run().cloned() else {
            return UpdateOutcome::handled(Vec::new());
        };
        self.active_run = Some(run.clone());
        self.pending_open_run = Some(run.id.clone());
        self.screen = ScreenId::RunMap;
        self.run_detail_tab = RunDetailTab::Dag;
        self.selected_node = 0;
        self.voice.clear();
        self.voice_scroll = 0;
        self.voice_tailing = true;
        self.voice_unread_below = 0;
        UpdateOutcome::handled(vec![
            Effect::GetRun {
                run_id: run.id.clone(),
            },
            Effect::GetWorkflowGraph {
                workflow: run.workflow,
                run_id: Some(run.id),
            },
        ])
    }

    fn open_decision_for_run(&mut self, run: &RunView) -> UpdateOutcome {
        if let Some(open_dec) = run.decisions.iter().find(|d| d.open) {
            self.active_run = Some(run.clone());
            self.pending_open_decision = Some(open_dec.id.clone());
            return UpdateOutcome::handled(vec![Effect::GetDecision {
                run_id: run.id.clone(),
                decision_id: open_dec.id.clone(),
            }]);
        }
        self.pending_open_decision_run = Some(run.id.clone());
        UpdateOutcome::handled(vec![Effect::GetRun {
            run_id: run.id.clone(),
        }])
    }

    fn open_start_form(&mut self) -> UpdateOutcome {
        self.screen = ScreenId::StartForm;
        self.start_form.focus = Some(StartField::Workflow);
        self.start_form.typing = false;
        let mut effects = Vec::new();
        if let Some(wf) = self.workflows.get(self.start_form.selected_workflow) {
            let name = wf.name.clone();
            if self
                .start_form
                .workflow_detail
                .as_ref()
                .is_none_or(|d| d.name != name)
            {
                effects.push(Effect::GetWorkflow { name: name.clone() });
            }
            if !self.workflow_graphs.contains_key(&name) {
                effects.push(Effect::GetWorkflowGraph {
                    workflow: name,
                    run_id: None,
                });
            }
        }
        UpdateOutcome::handled(effects)
    }

    fn step_start_workflow(&mut self, delta: isize) -> UpdateOutcome {
        if self.workflows.is_empty() {
            return UpdateOutcome::handled(Vec::new());
        }
        let next = if delta >= 0 {
            (self.start_form.selected_workflow + 1) % self.workflows.len()
        } else if self.start_form.selected_workflow == 0 {
            self.workflows.len() - 1
        } else {
            self.start_form.selected_workflow - 1
        };
        self.start_form.selected_workflow = next;
        self.start_form.selected_gates.clear();
        self.start_form.inputs.clear();
        self.start_form.focus = Some(StartField::Workflow);
        let mut effects = Vec::new();
        if let Some(wf) = self.workflows.get(next) {
            effects.push(Effect::GetWorkflow {
                name: wf.name.clone(),
            });
            effects.push(Effect::GetWorkflowGraph {
                workflow: wf.name.clone(),
                run_id: None,
            });
        }
        UpdateOutcome::handled(effects)
    }

    fn start_form_fields(&self) -> Vec<StartField> {
        let mut fields = vec![StartField::Workflow, StartField::Request];
        for i in 0..self.start_form.gate_names().len() {
            fields.push(StartField::Gate(i));
        }
        for i in 0..self.start_form.custom_input_names().len() {
            fields.push(StartField::Input(i));
        }
        fields
    }

    fn fetch_effects_for_run_detail_tab(&self, run: &RunView) -> Vec<Effect> {
        match self.run_detail_tab {
            RunDetailTab::Dag => vec![Effect::GetWorkflowGraph {
                workflow: run.workflow.clone(),
                run_id: Some(run.id.clone()),
            }],
            RunDetailTab::Voice => Vec::new(),
            RunDetailTab::Receipt => vec![Effect::GetRunReceipt {
                run_id: run.id.clone(),
            }],
            RunDetailTab::Events => vec![Effect::GetRunEvents {
                run_id: run.id.clone(),
            }],
        }
    }

    fn fetch_effect_for_settings_scope(&self, scope: SettingsScope) -> Effect {
        match scope {
            SettingsScope::Organization => Effect::GetPolicyStatus,
            SettingsScope::Person | SettingsScope::Project => Effect::GetConfig {
                scope: Some(scope.as_str().to_string()),
            },
        }
    }

    fn available_runner_overrides(&self) -> Vec<String> {
        let mut names = Vec::new();
        for src in [&self.project_config.source, &self.person_config.source] {
            let mut in_runners = false;
            let mut runner_indent: Option<usize> = None;
            for raw in src.lines() {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let indent = raw.len().saturating_sub(raw.trim_start().len());
                if indent == 0 {
                    in_runners = trimmed == "runners:" || trimmed.starts_with("runners: ");
                    runner_indent = None;
                    continue;
                }
                if !in_runners {
                    continue;
                }
                let target_indent = *runner_indent.get_or_insert(indent);
                if indent == target_indent {
                    if let Some((key, _)) = trimmed.split_once(':') {
                        let candidate = key.trim().trim_matches(['"', '\'']);
                        if RunnerName::parse(candidate).is_ok()
                            && !names.iter().any(|n| n == candidate)
                        {
                            names.push(candidate.to_string());
                        }
                    }
                }
            }
        }
        if names.is_empty() {
            for p in &self.providers {
                if RunnerName::parse(&p.id).is_ok() && !names.contains(&p.id) {
                    names.push(p.id.clone());
                }
            }
        }
        names
    }

    fn navigate_to_settings(&mut self) {
        self.screen = ScreenId::Settings;
        self.pending_open_run = None;
        self.pending_open_decision_run = None;
        self.pending_open_decision = None;
    }

    fn clamp_selected_node(&mut self) {
        if let Some(run) = &self.active_run {
            if run.route.nodes.is_empty() {
                self.selected_node = 0;
            } else {
                self.selected_node = self.selected_node.min(run.route.nodes.len() - 1);
            }
        }
    }
}

/// Builds a rich deterministic [`TuiApp`] fixture for headless `TestBackend`
/// geometry, rendering, and navigation tests.
#[must_use]
pub fn seeded_app() -> TuiApp {
    use yunta_domain::document::TokenTotals;
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::NodePath;
    use yunta_protocol::views::{
        DecisionSummaryView, GraphEdgeView, GraphNodeView, NodeRouteView, RouteView, UsageView,
        WorkflowPlace,
    };

    let dec = yunta_render::stories::sample_plan_review_decision();
    let run_waiting_id = RunId::from_parts(1_700_000_000_001, 1);
    let run_running_id = RunId::from_parts(1_700_000_000_002, 2);
    let run_stopped_id = RunId::from_parts(1_700_000_000_003, 3);
    let mut dec_seeded = dec;
    dec_seeded.run = run_waiting_id.clone();

    let run_waiting = RunView {
        id: run_waiting_id.clone(),
        revision: 4,
        workflow: "fragua".into(),
        status: RunStatus::Waiting,
        stop_reason: None,
        outcome: None,
        request: Some("Cap retry backoff for HTTP 504".into()),
        base_sha: "abc1234".into(),
        head_commit: "def5678".into(),
        branch: Some("yunta/retry-backoff".into()),
        route: RouteView {
            nodes: vec![
                NodeRouteView {
                    path: NodePath::parse("plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "agent".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "done".into(),
                    visits: 1,
                    parked_by: None,
                },
                NodeRouteView {
                    path: NodePath::parse("approve-plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "gate".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "waiting".into(),
                    visits: 1,
                    parked_by: Some(dec_seeded.id.clone()),
                },
                NodeRouteView {
                    path: NodePath::parse("implement").unwrap_or_else(|_| NodePath::example()),
                    kind: "tasks".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "pending".into(),
                    visits: 0,
                    parked_by: None,
                },
            ],
        },
        tasks: Vec::new(),
        decisions: vec![DecisionSummaryView {
            id: dec_seeded.id.clone(),
            kind: DecisionKind::Gate,
            node: dec_seeded.node.clone(),
            open: true,
            note_count: dec_seeded.notes.len(),
            resolved_option: None,
            expires_at: None,
        }],
        findings: dec_seeded.findings.clone(),
        sessions: Vec::new(),
        usage: UsageView {
            tokens: TokenTotals {
                uncached_input: 1200,
                cache_write: 400,
                cache_read: 8000,
                output: 350,
                weighted_tokens: 4100,
            },
            weighted_tokens: 4100,
            cap: 2_000_000,
            cache_hit_rate: 0.87,
        },
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
    };

    let run_running = RunView {
        id: run_running_id.clone(),
        revision: 3,
        workflow: "bugfix-repro".into(),
        status: RunStatus::Running,
        stop_reason: None,
        outcome: None,
        request: Some("Investigate rotated signing key 401".into()),
        base_sha: "1112223".into(),
        head_commit: "4445556".into(),
        branch: Some("yunta/auth-rotation".into()),
        route: RouteView {
            nodes: vec![NodeRouteView {
                path: NodePath::parse("reproduce").unwrap_or_else(|_| NodePath::example()),
                kind: "agent".into(),
                in_walk: true,
                excluded_reason: None,
                status: "running".into(),
                visits: 1,
                parked_by: None,
            }],
        },
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
    };

    let run_stopped = RunView {
        id: run_stopped_id,
        revision: 2,
        workflow: "test-coverage".into(),
        status: RunStatus::Stopped,
        stop_reason: Some(yunta_domain::event::StopReason::Person),
        outcome: None,
        request: Some("Add ledger-core replay tests".into()),
        base_sha: "7778889".into(),
        head_commit: "7778889".into(),
        branch: Some("yunta/ledger-tests".into()),
        route: RouteView { nodes: Vec::new() },
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
    };

    let graph = WorkflowGraphView {
        workflow: "fragua".into(),
        nodes: vec![
            GraphNodeView {
                id: "plan".into(),
                kind: "agent".into(),
                standby: false,
                status: Some("done".into()),
            },
            GraphNodeView {
                id: "approve-plan".into(),
                kind: "gate".into(),
                standby: false,
                status: Some("waiting".into()),
            },
            GraphNodeView {
                id: "implement".into(),
                kind: "tasks".into(),
                standby: false,
                status: Some("pending".into()),
            },
        ],
        edges: vec![
            GraphEdgeView {
                from: "plan".into(),
                to: "approve-plan".into(),
                kind: "read".into(),
                label: "tasks".into(),
            },
            GraphEdgeView {
                from: "approve-plan".into(),
                to: "implement".into(),
                kind: "branch".into(),
                label: "approve".into(),
            },
            GraphEdgeView {
                from: "approve-plan".into(),
                to: "plan".into(),
                kind: "loop_back".into(),
                label: "adjust".into(),
            },
        ],
    };

    let mut gates = BTreeMap::new();
    gates.insert(
        "depth".to_string(),
        vec!["approve".to_string(), "adjust".to_string()],
    );

    let mut app = TuiApp::new();
    app.bootstrapped = true;
    app.connection.last_revision = 4;
    app.runs = vec![run_waiting.clone(), run_running, run_stopped];
    app.selected_run_id = Some(run_waiting_id.clone());
    app.active_run = Some(run_waiting);
    app.workflows = vec![WorkflowSummaryView {
        name: "fragua".into(),
        description: "Plan, implement, and verify changes".into(),
        place: WorkflowPlace::Project,
        node_count: 3,
    }];
    app.start_form.workflow_detail = Some(WorkflowSourceView {
        name: "fragua".into(),
        place: WorkflowPlace::Project,
        revision: "rev-1".into(),
        source: "version: 1\n".into(),
        inputs: vec!["request".into()],
        gates,
    });
    app.workflow_graphs.insert("fragua".into(), graph.clone());
    app.run_graphs.insert(run_waiting_id, graph);
    app.plan_review = Some(PlanReviewState::new(
        dec_seeded,
        4,
        (DEFAULT_VIEWPORT_COLS, DEFAULT_VIEWPORT_ROWS),
    ));
    app
}
