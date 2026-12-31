//! Pure, deterministic TUI state machine (`TuiApp`) testable headlessly
//! against [`ratatui::backend::TestBackend`] at 60x24, 80x24, and 120x35.
//!
//! Reads only `yunta-protocol` views and emits protocol-only [`Effect`] values.
//! Never references internal engine run-state types or folds raw events.

pub(crate) mod model_lists;
pub(crate) mod model_picker;
pub(crate) mod new_run;
pub mod plans_and_prices;
mod quick_grant;
pub(crate) mod run;
pub(crate) mod settings;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use jiff::tz::TimeZone;
use surco_tty::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseKind};
use yunta_domain::breakdown::counted;
use yunta_domain::event::RunStatus;
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::mark::{Answerer, Mark};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    MergeQueueStatusView, Method, PolicyStatusView, Role, RunPruneResult,
};
use yunta_protocol::usage::{ProviderPricesView, ProviderQuotasView};
use yunta_protocol::views::{
    DaemonStatusView, MigrationDomain, MigrationSeverity, PackSummary, PendingMigrationView,
    ProjectInitView, ProviderStatusView, RunView, WorkflowGraphView, WorkflowSummaryView,
};
use yunta_render::model_picker::ModelLists;
use yunta_render::next_model::same_model_button;
use yunta_render::plan::goes_on_lines;
use yunta_render::provider_probe::ProviderProbe;
use yunta_render::views::{ordered_runs, RunGroup};

use crate::editor::{
    enrich_config_daemon_diagnostics, enrich_workflow_daemon_diagnostics, EditorOutcome,
    EditorRequest, EditorTarget,
};
use crate::intent::{fuzzy_rank, fuzzy_rank_fields, Effect, News, SettingsScope, TextEditBuffer};
use plans_and_prices::Latest;
use run::opened::StartsAt;

pub use crate::secondary_state::{
    EditorRecoveryState, HealthMetricRow, HealthState, KnowledgeState, KnowledgeTab,
    MigrationConfirmState, MigrationsState, PaletteAction, PaletteItem, PaletteState,
};

/// The fewest columns every screen shows whole: the width of half a wide window.
pub(crate) const MIN_FULL_COLS: u16 = 60;

/// The fewest rows every screen shows whole: the height a terminal opens with.
pub(crate) const MIN_FULL_ROWS: u16 = 24;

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
    /// Start with actionable decisions and stops.
    Inbox,
    /// Open the grouped Runs list.
    Runs,
    /// Open the window of a run (`yunta status <run>`).
    Run(RunId),
    /// Open the window of a run at the decision that waits (`yunta decide <run>`).
    Decide(RunId),
}

/// Top-level screen in the native Ratatui TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenId {
    Inbox,
    Runs,
    NewRun,
    Run,
    Health,
    Knowledge,
    Packs,
    Providers,
    Daemon,
    Migrations,
    Settings,
    EditorDiagnostics,
}

/// Sub-tab inside the Work cockpit (`Runs`, `Queue`, `Initiatives`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkTab {
    Runs,
    Queue,
    Initiatives,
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

/// Pending 2-step confirmation for a run or setup action.
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleConfirm {
    pub title: String,
    pub consequence: String,
    pub effect: Effect,
}

/// Where the preview of what initializing a project writes stands.
#[derive(Debug, Clone)]
pub enum InitPreview {
    Loading,
    Ready(Box<ProjectInitView>),
}

/// Scoped CAS configuration buffer inside `ScreenId::Settings`.
#[derive(Debug, Clone, Default)]
pub struct ScopeConfigState {
    pub(crate) target: Option<crate::settings_calls::Target>,
    pub(crate) fields: settings::Fields,
    pub loaded: bool,
    pub dirty: bool,
    /// True while a `config.check` / `config.save` sequence is in flight for this scope,
    /// serializing saves and blocking concurrent edits until the save settles.
    pub saving: bool,
    pub revision: Option<String>,
    pub source: String,
    /// Highest `Effect::GetConfig` request id issued for this scope; older responses are
    /// dropped as obsolete regardless of network arrival order.
    pub latest_req_id: u64,
    /// Request id of the post-save `Effect::GetConfig` dispatched by `News::ConfigSaved`.
    pub save_reload_req_id: Option<u64>,
    /// Source acknowledged by the most recent `News::ConfigSaved` paired with `save_reload_req_id`.
    pub last_saved_source: Option<String>,
}

/// Origin of `TuiApp::last_error` so successful unrelated background refreshes never clear
/// an error from another domain before the user reads or dismisses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ErrorSource {
    Generic,
    ProjectInit,
    Migration,
    ProviderModels,
    Practice,
    NewRunStart,
    ConfigSave(SettingsScope),
    WorkflowSave(String),
}

fn is_connection_error(err: &ProtocolError) -> bool {
    use yunta_protocol::error::rule;
    if matches!(
        err.rule.as_deref(),
        Some(
            "daemon_offline"
                | rule::DAEMON_UNREACHABLE
                | rule::DAEMON_START_TIMEOUT
                | rule::DAEMON_SPAWN_FAILED
                | rule::DAEMON_CONNECT_ABORTED
                | rule::DAEMON_CLOSED
                | rule::DAEMON_DISCONNECTED
                | rule::DAEMON_PERMISSION_DENIED
                | rule::DAEMON_STALE_SOCKET
                | rule::SERVER_UNREACHABLE
                | rule::TLS_UNTRUSTED
                | rule::TLS_PEM_IO
                | rule::INVALID_CLIENT_IDENTITY
                | rule::REQUEST_TIMEOUT
                | rule::NETWORK_UNREACHABLE
                | rule::WS_HTTP_STATUS
                | rule::WS_CONNECT
                | rule::UNAVAILABLE
        )
    ) {
        return true;
    }
    err.code == ErrorCode::Unavailable && err.rule.is_none()
}

/// What only the program in the terminal can do: it has the screen, the disk and the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Foreground {
    Suspend,
    /// Edits the text of the run's box in the person's editor.
    EditText(String),
    /// Opens a file of the run's working copy in the person's editor.
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
    },
    Copy(String),
    /// Writes a file in the folder the terminal was opened in.
    Save {
        name: String,
        contents: String,
    },
    StartPractice,
}

/// Output produced by handling one input event or daemon [`News`] message.
#[derive(Debug, Clone, Default)]
pub struct UpdateOutcome {
    pub effects: Vec<Effect>,
    pub handled: bool,
    pub exit: Option<TuiExit>,
    pub foreground: Option<Foreground>,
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
            foreground: None,
        }
    }
}

pub(crate) fn run_search_fields<'a>(
    run: &'a RunView,
    decision: Option<&'a yunta_protocol::views::DecisionSummaryView>,
) -> [&'a str; 12] {
    let target = run.target.as_ref();
    [
        run.id.as_str(),
        run.id.short_id(),
        &run.workflow,
        run.request.as_deref().unwrap_or(""),
        run.status.as_str(),
        target.map_or_else(
            || run.project.as_deref().unwrap_or(""),
            |t| t.project_id.as_str(),
        ),
        target.and_then(|t| t.workspace.as_deref()).unwrap_or(""),
        target.and_then(|t| t.repository.as_deref()).unwrap_or(""),
        target.map_or("", |t| t.repository_id.as_str()),
        target.and_then(|t| t.work_item.as_deref()).unwrap_or(""),
        decision.map_or("", |d| d.id.as_str()),
        decision.map_or("", |d| d.node.as_str()),
    ]
}

/// Complete native Ratatui TUI application state machine.
#[derive(Debug, Clone)]
pub struct TuiApp {
    pub screen: ScreenId,
    pub work_tab: WorkTab,
    pub initial_view: InitialView,
    pub bootstrapped: bool,
    pub viewport: (u16, u16),
    pub target_label: String,
    pub terminal_focused: bool,
    pub focus_explicitly_lost: bool,
    pub connection: ConnectionState,

    pub runs: Vec<RunView>,
    pub show_all_runs: bool,
    pub selected_run_id: Option<RunId>,
    pub run_filter: TextEditBuffer,
    pub filter_active: bool,
    pub prior_filter_text: String,
    prior_selection: (Option<crate::inbox::Selection>, Option<RunId>),
    pub pending_g_prefix: bool,
    pub space_chord: bool,
    quick_grant: Option<quick_grant::QuickGrant>,

    /// The workflows of the project the terminal was opened in.
    pub workflows: Vec<WorkflowSummaryView>,
    pub run_graphs: BTreeMap<RunId, WorkflowGraphView>,
    pub run_graph_revisions: BTreeMap<RunId, u64>,
    pub in_flight_run_graphs: BTreeSet<RunId>,
    pub new_runs: new_run::NewRuns,
    /// Whether the screen on display settles what stopped a New run, so leaving it goes back there.
    settles_new_run: bool,
    pub(crate) run_screens: run::opened::RunScreens,
    /// The time, as the program in the terminal last read it.
    pub now: Timestamp,
    /// The time zone of this computer, which is where whoever reads is.
    pub zone: TimeZone,

    /// What a person came to Settings to choose from the window of a run.
    choosing_takeover: Option<settings::agent_profiles::ChoosingTakeover>,
    pub daemon_status: Option<DaemonStatusView>,
    pub connected_role: Option<Role>,
    /// What initializing each project writes, by the project a request names.
    pub init_previews: BTreeMap<Option<String>, InitPreview>,
    pub init_applying: bool,
    /// The first line of the preview on display in the confirmation.
    pub starter_config_scroll: usize,
    pub providers: Vec<ProviderStatusView>,
    /// The models of each provider, as Providers shows them.
    pub model_lists: ModelLists,
    /// Why the last question about them got no answer.
    pub model_lists_error: Option<String>,
    /// What is left of each plan.
    pub quotas: Latest<ProviderQuotasView>,
    /// What each model costs.
    pub prices: Latest<ProviderPricesView>,
    pub selected_provider: usize,
    pub providers_detail_scroll: usize,
    /// The last probe asked for each provider, painted in the provider's detail pane.
    pub provider_probes: BTreeMap<String, ProviderProbe>,
    pub migrations: MigrationsState,
    pub packs: Vec<PackSummary>,
    pub project_packs: Vec<PackSummary>,
    pub global_packs: Vec<PackSummary>,
    pub global_pack_keys: BTreeSet<(String, String)>,
    pub selected_pack: usize,
    pub(crate) inbox_selection: Option<crate::inbox::Selection>,
    pub(crate) verifications: BTreeMap<RunId, yunta_protocol::views::VerifyReport>,
    /// The list a run or New run was opened from, which is where leaving it goes.
    detail_origin: ScreenId,
    pub(crate) practice: Option<std::path::PathBuf>,
    pub(crate) practice_prompt: bool,
    pub health: HealthState,
    pub knowledge: KnowledgeState,
    pub merge_queue: Option<MergeQueueStatusView>,
    pub selected_queue_item: usize,
    pub initiatives: Vec<InitiativeView>,
    pub selected_initiative: usize,

    pub palette: PaletteState,
    pub show_help: bool,
    pub help_scroll: usize,

    pub pending_editor: Option<EditorRequest>,
    pub pending_workflow_edit: Option<String>,
    pub pending_config_edit: Option<SettingsScope>,
    /// Name of the workflow whose `workflow.check` / `workflow.save` pipeline is currently in flight.
    pub saving_workflow: Option<String>,
    pub editor_recovery: Option<EditorRecoveryState>,
    /// Monotonic request id generator for `Effect::GetConfig` so out-of-order reloads are dropped.
    pub next_config_req_id: u64,
    /// Exact `(scope, req_id)` armed when the operator explicitly presses `r` in conflict recovery
    /// so an unsolicited or stale `ConfigLoaded` cannot silently clear a 409 conflict.
    pub awaiting_conflict_reload: Option<(SettingsScope, u64)>,
    pub previous_screen_before_editor: ScreenId,

    pub settings_scope: SettingsScope,
    pub(crate) owners: settings::owners::Owners,
    pub person_config: ScopeConfigState,
    pub project_config: ScopeConfigState,
    pub org_config: ScopeConfigState,
    /// What the organization lets each project use, and what they used of it.
    pub org_policy: Option<Box<PolicyStatusView>>,
    pub settings_edit_line: TextEditBuffer,
    pub editing_settings: bool,
    pub(crate) editing_field: Option<settings::Edit>,
    pub settings_scroll: usize,
    /// The layer whose agent profiles are on display.
    agent_profiles_shown: Option<SettingsScope>,

    pub lifecycle_confirm: Option<LifecycleConfirm>,
    pub last_prune_preview: Option<RunPruneResult>,
    pub notice: Option<String>,
    pub last_error: Option<ProtocolError>,
    pub(crate) last_error_source: Option<ErrorSource>,
    /// First visible detail row, or `None` while the notice is collapsed.
    pub(crate) error_scroll: Option<usize>,
}

impl Default for TuiApp {
    fn default() -> Self {
        Self::new()
    }
}

impl TuiApp {
    /// Creates a new TUI app starting in Inbox.
    #[must_use]
    pub fn new() -> Self {
        Self::with_initial_view(InitialView::Inbox)
    }

    /// Creates a new TUI app targeting `initial`.
    #[must_use]
    pub fn with_initial_view(initial: InitialView) -> Self {
        let screen = match &initial {
            InitialView::Inbox => ScreenId::Inbox,
            // The window of a run opens as soon as it can ask for the run.
            InitialView::Runs | InitialView::Run(_) | InitialView::Decide(_) => ScreenId::Runs,
        };
        Self {
            screen,
            work_tab: WorkTab::Runs,
            initial_view: initial,
            bootstrapped: false,
            viewport: (DEFAULT_VIEWPORT_COLS, DEFAULT_VIEWPORT_ROWS),
            target_label: "local".to_string(),
            terminal_focused: false,
            focus_explicitly_lost: false,
            connection: ConnectionState::default(),
            runs: Vec::new(),
            show_all_runs: false,
            selected_run_id: None,
            run_filter: TextEditBuffer::new(),
            filter_active: false,
            prior_filter_text: String::new(),
            prior_selection: (None, None),
            pending_g_prefix: false,
            space_chord: false,
            quick_grant: None,
            workflows: Vec::new(),
            run_graphs: BTreeMap::new(),
            run_graph_revisions: BTreeMap::new(),
            in_flight_run_graphs: BTreeSet::new(),
            new_runs: new_run::NewRuns::default(),
            settles_new_run: false,
            run_screens: run::opened::RunScreens::default(),
            now: Timestamp::from_millis(0),
            zone: TimeZone::system(),
            choosing_takeover: None,
            daemon_status: None,
            connected_role: None,
            init_previews: BTreeMap::new(),
            init_applying: false,
            starter_config_scroll: 0,
            providers: Vec::new(),
            model_lists: ModelLists::default(),
            model_lists_error: None,
            quotas: Latest::default(),
            prices: Latest::default(),
            selected_provider: 0,
            providers_detail_scroll: 0,
            provider_probes: BTreeMap::new(),
            migrations: MigrationsState::default(),
            packs: Vec::new(),
            project_packs: Vec::new(),
            global_packs: Vec::new(),
            global_pack_keys: BTreeSet::new(),
            selected_pack: 0,
            inbox_selection: None,
            verifications: BTreeMap::new(),
            detail_origin: ScreenId::Runs,
            practice: None,
            practice_prompt: false,
            health: HealthState::default(),
            knowledge: KnowledgeState::default(),
            merge_queue: None,
            selected_queue_item: 0,
            initiatives: Vec::new(),
            selected_initiative: 0,
            palette: PaletteState::default(),
            show_help: false,
            help_scroll: 0,
            pending_editor: None,
            pending_workflow_edit: None,
            pending_config_edit: None,
            saving_workflow: None,
            editor_recovery: None,
            next_config_req_id: 0,
            awaiting_conflict_reload: None,
            previous_screen_before_editor: ScreenId::Runs,
            settings_scope: SettingsScope::Project,
            owners: settings::owners::Owners::default(),
            person_config: ScopeConfigState::default(),
            project_config: ScopeConfigState::default(),
            org_config: ScopeConfigState::default(),
            org_policy: None,
            settings_edit_line: TextEditBuffer::new(),
            editing_settings: false,
            editing_field: None,
            settings_scroll: 0,
            agent_profiles_shown: None,
            lifecycle_confirm: None,
            last_prune_preview: None,
            notice: None,
            last_error: None,
            last_error_source: None,
            error_scroll: None,
        }
    }

    /// Emits one-shot startup hydration effects (never re-emitted on resize).
    pub fn bootstrap(&mut self) -> Vec<Effect> {
        if self.bootstrapped {
            return Vec::new();
        }
        self.bootstrapped = true;
        self.migrations.loading = true;
        let mut effects = vec![
            Effect::GetDaemonStatus,
            Effect::LoadMigrationPlan,
            Effect::ListRuns { all: true },
            Effect::GetProject { project: None },
            Effect::ListWorkflows { project: None },
            Effect::GetProviderStatus,
            Effect::GetMergeQueueStatus,
            Effect::ListInitiatives,
        ];
        effects.extend(self.model_lists_wanted());
        let opened = match self.initial_view.clone() {
            InitialView::Inbox | InitialView::Runs => return effects,
            InitialView::Run(id) => self.open_run(&id, StartsAt::Reading),
            InitialView::Decide(id) => self.open_run(&id, StartsAt::Decision(None)),
        };
        effects.extend(opened.effects);
        effects
    }

    /// Returns the live maintenance reason strictly from the latest `DaemonStatusView`,
    /// never from a stale connect-time cache.
    #[must_use]
    pub fn maintenance_reason(&self) -> Option<&str> {
        self.daemon_status
            .as_ref()
            .and_then(|status| status.maintenance_reason.as_deref())
    }

    /// Returns `true` while the latest `DaemonStatusView` reports Maintenance Mode.
    #[must_use]
    pub fn is_in_maintenance(&self) -> bool {
        self.maintenance_reason().is_some()
    }

    /// Returns `true` only when the authenticated transport role authorizes Admin-only
    /// configuration, project initialization, and migration apply mutations.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.connected_role.is_some_and(|role| {
            role.can_invoke(Method::ConfigSave)
                && role.can_invoke(Method::ProjectInit)
                && role.can_invoke(Method::MigrationApply)
        })
    }

    /// Returns the ordered unique list of provider IDs across status and model catalog views.
    #[must_use]
    pub fn provider_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for p in &self.providers {
            if !ids.contains(&p.id) {
                ids.push(p.id.clone());
            }
        }
        for list in self.model_lists.providers() {
            let id = list.provider.as_str();
            if !ids.iter().any(|known| known == id) {
                ids.push(id.to_string());
            }
        }
        ids
    }

    /// Maps a protocol config scope string onto an editable TUI Settings scope.
    pub(crate) fn editable_settings_scope(scope: &str) -> Option<SettingsScope> {
        match scope {
            "project" => Some(SettingsScope::Project),
            "person" => Some(SettingsScope::Person),
            "organization" | "org" => Some(SettingsScope::Organization),
            _ => None,
        }
    }

    /// Returns advisory `ConfigYaml` migration items matching the given Settings scope.
    #[must_use]
    pub fn advisory_config_migrations_for(
        &self,
        scope: SettingsScope,
    ) -> Vec<&PendingMigrationView> {
        if scope == SettingsScope::Organization {
            return Vec::new();
        }
        let Some(plan) = &self.migrations.plan else {
            return Vec::new();
        };
        plan.items
            .iter()
            .filter(|item| {
                item.domain == MigrationDomain::ConfigYaml
                    && item.severity == MigrationSeverity::Advisory
                    && match scope {
                        SettingsScope::Person => item.id.starts_with("config.person."),
                        SettingsScope::Project => !item.id.starts_with("config.person."),
                        SettingsScope::Organization
                        | SettingsScope::Shared
                        | SettingsScope::Registration => false,
                    }
            })
            .collect()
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
        let ranked = fuzzy_rank_fields(query, &base, |run| {
            run_search_fields(run, self.run_row(run).decision)
        });
        let ranked = ranked.into_iter().filter_map(|idx| base.get(idx).copied());
        let mut ranked: Vec<&RunView> = ranked.collect();
        ranked.sort_by_key(|run| RunGroup::of(run));
        ranked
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
            SettingsScope::Shared | SettingsScope::Registration => &self.owners.draft,
        }
    }

    fn config_state_mut(&mut self, scope: SettingsScope) -> &mut ScopeConfigState {
        match scope {
            SettingsScope::Person => &mut self.person_config,
            SettingsScope::Project => &mut self.project_config,
            SettingsScope::Organization => &mut self.org_config,
            SettingsScope::Shared | SettingsScope::Registration => &mut self.owners.draft,
        }
    }

    /// Handles terminal resize/reflow cleanly across every screen.
    pub fn on_resize(&mut self, cols: u16, rows: u16) {
        self.viewport = (cols, rows);
        self.migrations.on_resize(cols, rows);
    }

    /// The terminal took the focus or lost it, and nothing is signed without it. Coming back reads
    /// the run on display again: a person who left to edit the configuration changed what its
    /// decision offers, and no event says so.
    pub fn on_focus(&mut self, focused: bool) -> Vec<Effect> {
        let back = focused && self.focus_explicitly_lost;
        self.terminal_focused = focused;
        self.focus_explicitly_lost = !focused;
        if back {
            self.come_back_to_the_run()
        } else {
            Vec::new()
        }
    }

    /// Whether the stream is live: connected and not resyncing.
    fn is_live(&self) -> bool {
        self.connection.connected && !self.connection.resyncing
    }

    /// Prepares app state for POSIX shell suspension (`Ctrl+Z`): clears pending
    /// chords and disarms any armed confirmation while retaining drafts & selection.
    pub fn on_suspend(&mut self) {
        self.space_chord = false;
        self.pending_g_prefix = false;
        self.lifecycle_confirm = None;
        self.migrations.disarm_confirm();
    }

    /// Handles bracketed paste events strictly inside active text modes.
    pub fn handle_paste(&mut self, raw: &str) -> UpdateOutcome {
        if self.palette.open {
            self.palette.query.insert_paste(raw);
            self.palette.selected = 0;
            return UpdateOutcome::handled(Vec::new());
        }
        if self.chooses_for_an_agent_profile() {
            return self.paste_in_agent_profile_view(raw);
        }
        if self.screen == ScreenId::Run {
            return self.paste_in_run(raw);
        }
        if self.filter_active {
            self.run_filter.insert_paste(raw);
            self.sync_selected_run_after_filter();
            return UpdateOutcome::handled(Vec::new());
        }
        if self.screen == ScreenId::NewRun {
            return self.paste_in_new_run(raw);
        }
        if self.knowledge.searching {
            self.knowledge.query.insert_paste(raw);
            return UpdateOutcome::handled(Vec::new());
        }
        if self.editing_settings {
            self.paste_setting(raw);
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
        let from = self.screen;
        let mut outcome = self.handle_key_on_screen(key, is_repeat);
        self.leave_screen(from);
        outcome.effects.extend(self.follow_agent_profiles());
        outcome
    }

    /// Lets go of what belongs to the screen `from`, when a step or an answer left it.
    fn leave_screen(&mut self, from: ScreenId) {
        if from == ScreenId::NewRun && self.screen != from {
            self.new_run_left_behind();
        }
        match self.screen {
            ScreenId::Settings | ScreenId::Providers | ScreenId::Migrations | ScreenId::Packs => {
                self.settles_new_run |= from == ScreenId::NewRun;
            }
            ScreenId::EditorDiagnostics => {}
            _ => {
                self.settles_new_run = false;
                self.choosing_takeover = None;
            }
        }
        self.leave_the_run_left_behind();
    }

    fn handle_key_on_screen(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
        // The window of a run has one table for all its keys, those of the terminal included.
        if self.screen == ScreenId::Run && !self.is_covered() {
            if self.handle_error_shortcut(key.code) {
                return UpdateOutcome::handled(Vec::new());
            }
            return self.press_in_run(key, is_repeat);
        }

        if key.is_ctrl_z() {
            self.on_suspend();
            return UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: None,
                foreground: Some(Foreground::Suspend),
            };
        }

        if key.is_ctrl_c() {
            // Exit innermost modal/editor first, retaining drafts; exit base TUI with 130.
            if self.cancel_inner_overlay() {
                return UpdateOutcome::handled(Vec::new());
            }
            if self.screen == ScreenId::NewRun {
                return self.step_out_of_new_run();
            }
            return UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: Some(TuiExit::Interrupted),
                foreground: None,
            };
        }

        // Terminals that never send unsolicited initial CSI I still prove focus on
        // the first deliberate non-Enter keystroke unless FocusLost was observed.
        if !self.focus_explicitly_lost && !self.terminal_focused && key.code != KeyCode::Enter {
            self.terminal_focused = true;
        }

        if self.practice_prompt {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('q' | 'i') => {
                    self.practice_prompt = false;
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter
                    if !is_repeat
                        && self.practice.is_some()
                        && self.terminal_focused
                        && self.viewport.0 >= MIN_FULL_COLS
                        && self.viewport.1 >= MIN_FULL_ROWS
                        && self.can_practice() =>
                {
                    UpdateOutcome {
                        foreground: Some(Foreground::StartPractice),
                        ..UpdateOutcome::handled(Vec::new())
                    }
                }
                _ => UpdateOutcome::handled(Vec::new()),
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
                    if !self.connection.connected || self.connection.resyncing {
                        self.lifecycle_confirm = None;
                        self.notice = Some(
                            "Daemon offline or resyncing; confirmation disarmed until live state recovers."
                                .to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    let eligible = match &pending.effect {
                        Effect::StopRun { run_id } => {
                            self.can(Method::RunStop)
                                && self
                                    .runs
                                    .iter()
                                    .any(|r| &r.id == run_id && r.status.is_live())
                        }
                        Effect::ResumeRun { run_id, .. } => {
                            self.can(Method::RunResume)
                                && self
                                    .runs
                                    .iter()
                                    .any(|r| &r.id == run_id && r.status == RunStatus::Stopped)
                        }
                        _ => true,
                    };
                    if !eligible {
                        self.lifecycle_confirm = None;
                        self.notice =
                            Some("The run or your access changed. Review the run again.".into());
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if matches!(pending.effect, Effect::InitProject { .. }) && !self.is_admin() {
                        self.lifecycle_confirm = None;
                        self.notice = Some(
                            "Ask a project Admin to initialize .yunta/config.yaml.".to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    self.lifecycle_confirm = None;
                    if let Effect::Settings(call) = pending.effect {
                        return self.confirm_settings(call);
                    }
                    if matches!(pending.effect, Effect::InitProject { .. }) {
                        self.init_applying = true;
                    }
                    if let Effect::GetConfig {
                        scope: Some(ref s), ..
                    } = pending.effect
                    {
                        let target_scope = match s.as_str() {
                            "person" => SettingsScope::Person,
                            "organization" | "org" => SettingsScope::Organization,
                            _ => SettingsScope::Project,
                        };
                        if self.config_state(target_scope).saving {
                            self.notice = Some(format!(
                                "Save in progress for {} config; wait for it to finish before discarding.",
                                target_scope.as_str()
                            ));
                            return UpdateOutcome::handled(Vec::new());
                        }
                        let cfg = self.config_state_mut(target_scope);
                        cfg.dirty = false;
                        cfg.save_reload_req_id = None;
                        cfg.last_saved_source = None;
                        self.notice = Some(format!(
                            "Discarded unsaved {} edits; reloading from daemon.",
                            target_scope.as_str()
                        ));
                        let fresh = self.fetch_effect_for_settings_scope(target_scope);
                        return UpdateOutcome::handled(vec![fresh]);
                    }
                    if let Effect::ProbeProvider { provider, turn } = pending.effect {
                        return self.probe(provider, turn);
                    }
                    UpdateOutcome::handled(vec![pending.effect])
                }
                KeyCode::Esc | KeyCode::Char('n') => {
                    self.lifecycle_confirm = None;
                    self.notice = Some("Action cancelled.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.starter_config_scroll = self.starter_config_scroll.saturating_sub(1);
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.starter_config_scroll = self.starter_config_scroll.saturating_add(1);
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        if self.chooses_for_an_agent_profile() {
            return self.handle_agent_profile_view_key(key);
        }

        // Command palette (`:` / `Ctrl+K`), `?` keymap, and expanded error details intercept first.
        if self.palette.open {
            return self.handle_palette_key(key);
        }
        if self.show_help {
            return self.handle_help_key(key);
        }
        if let Some(offset) = self.error_scroll {
            match key.code {
                KeyCode::Char('E') | KeyCode::Enter => self.error_scroll = None,
                KeyCode::Esc | KeyCode::Char('X' | 'q') => self.clear_last_error(),
                code => self.error_scroll = Some(self.scrolled_row(offset, code)),
            }
            return UpdateOutcome::handled(Vec::new());
        }
        if self.handle_error_shortcut(key.code) {
            return UpdateOutcome::handled(Vec::new());
        }
        // Open the palette or contextual help from any non-typing mode.
        if !self.is_typing_mode() && self.lifecycle_confirm.is_none() {
            if key.code == KeyCode::Char('k') && key.modifiers.contains(KeyModifiers::CONTROL)
                || (key.code == KeyCode::Char(':') && !self.space_chord)
            {
                if self.screen == ScreenId::EditorDiagnostics {
                    self.notice = Some(
                        "Resolve or discard the active editor recovery buffer before switching screens."
                            .to_string(),
                    );
                    return UpdateOutcome::handled(Vec::new());
                }
                self.open_palette();
                return UpdateOutcome::handled(Vec::new());
            }
            if key.code == KeyCode::Char('?') && !self.space_chord {
                self.open_help();
                return UpdateOutcome::handled(Vec::new());
            }
        }

        match self.screen {
            ScreenId::NewRun => self.handle_new_run_key(key),
            // Its keys are in its own table, and what covers it took this one.
            ScreenId::Run => UpdateOutcome::ignored(),
            ScreenId::Health => self.handle_health_key(key),
            ScreenId::Knowledge => self.handle_knowledge_key(key),
            ScreenId::Packs => self.handle_packs_key(key),
            ScreenId::Providers => self.handle_providers_key(key),
            ScreenId::Daemon => self.handle_daemon_key(key),
            ScreenId::Migrations => self.handle_migrations_key(key, is_repeat),
            ScreenId::Settings => self.handle_settings_key(key),
            ScreenId::EditorDiagnostics => self.handle_editor_diagnostics_key(key, is_repeat),
            ScreenId::Inbox => self.handle_inbox_key(key),
            ScreenId::Runs => self.handle_runs_key(key),
        }
    }

    fn handle_error_shortcut(&mut self, code: KeyCode) -> bool {
        if self.last_error.is_none() || !self.error_keys_available() {
            return false;
        }
        match code {
            KeyCode::Char('E') => self.error_scroll = Some(0),
            KeyCode::Char('X') => self.clear_last_error(),
            KeyCode::Esc if !self.screen_owns_esc_over_error() => self.clear_last_error(),
            _ => return false,
        }
        true
    }

    pub(crate) fn error_keys_available(&self) -> bool {
        if self.is_covered() {
            return false;
        }
        if self.screen == ScreenId::Run {
            return !self
                .run_screens
                .shown()
                .is_some_and(|screen| screen.field().is_some() || screen.picking.is_some());
        }
        !self.is_typing_mode()
    }

    pub(crate) fn screen_owns_esc_over_error(&self) -> bool {
        self.space_chord
            || self.filter_active
            || (matches!(self.screen, ScreenId::Inbox | ScreenId::Runs)
                && !self.run_filter.is_empty())
            || (self.screen == ScreenId::Health && self.health.inspecting)
            || matches!(
                self.screen,
                ScreenId::EditorDiagnostics | ScreenId::NewRun | ScreenId::Run
            )
    }

    pub(crate) fn set_last_error(&mut self, error: ProtocolError) {
        self.set_last_error_for(ErrorSource::Generic, error);
    }

    pub(crate) fn set_last_error_for(&mut self, source: ErrorSource, error: ProtocolError) {
        self.last_error = Some(error);
        self.last_error_source = Some(source);
        self.error_scroll = None;
    }

    pub(crate) fn clear_last_error(&mut self) {
        self.last_error = None;
        self.last_error_source = None;
        self.error_scroll = None;
    }

    pub(crate) fn clear_last_error_if(
        &mut self,
        predicate: impl FnOnce(Option<&ErrorSource>, &ProtocolError) -> bool,
    ) {
        let Some(err) = self.last_error.as_ref() else {
            return;
        };
        if predicate(self.last_error_source.as_ref(), err) {
            self.clear_last_error();
        }
    }

    /// Returns `true` when any text input buffer or modal confirmation owns printable keys.
    #[must_use]
    pub fn is_typing_mode(&self) -> bool {
        self.filter_active
            || self.editing_settings
            || self.knowledge.searching
            || self.new_run_takes_keys()
            || self.chooses_for_an_agent_profile()
            || (self.screen == ScreenId::Migrations && self.migrations.confirm.is_some())
            || (self.screen == ScreenId::EditorDiagnostics
                && self
                    .editor_recovery
                    .as_ref()
                    .is_some_and(|r| r.confirm_discard))
    }

    fn cancel_inner_overlay(&mut self) -> bool {
        if self.practice_prompt {
            self.practice_prompt = false;
            return true;
        }
        if self.palette.open {
            self.palette.open = false;
            return true;
        }
        if self.show_help {
            self.show_help = false;
            return true;
        }
        if self.error_scroll.take().is_some() {
            return true;
        }
        if self.lifecycle_confirm.take().is_some() || self.close_agent_profile_view() {
            return true;
        }
        if self.migrations.confirm.take().is_some() {
            return true;
        }
        if self.space_chord {
            self.space_chord = false;
            return true;
        }
        if self.filter_active {
            self.undo_filter();
            return true;
        }
        if self.knowledge.searching {
            self.knowledge.searching = false;
            return true;
        }
        if self.editing_settings {
            self.editing_field = None;
            self.settings_edit_line.clear();
            self.editing_settings = false;
            return true;
        }
        false
    }

    pub(crate) fn can_practice(&self) -> bool {
        self.target_label == "local"
            && self.is_live()
            && !self.is_in_maintenance()
            && self.can(Method::RunStart)
    }

    fn handle_inbox_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.filter_active {
            return self.handle_runs_key(key);
        }
        match key.code {
            KeyCode::Char('q') => UpdateOutcome {
                effects: Vec::new(),
                handled: true,
                exit: Some(TuiExit::Normal),
                foreground: None,
            },
            KeyCode::Char('g') if self.practice.is_some() && self.can_practice() => {
                self.practice_prompt = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Esc if !self.run_filter.is_empty() => {
                self.run_filter.clear();
                self.sync_selected_run_after_filter();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('1') | KeyCode::Esc => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('2'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('/') => {
                self.prior_selection = (self.inbox_selection.clone(), self.selected_run_id.clone());
                self.prior_filter_text = self.run_filter.as_str().to_owned();
                self.filter_active = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j' | 'k' | 'g' | 'G')
            | KeyCode::Down
            | KeyCode::Up
            | KeyCode::Home
            | KeyCode::End => {
                let inbox = self.inbox();
                let last = inbox.rows.len().saturating_sub(1);
                let index = match key.code {
                    KeyCode::Char('g') | KeyCode::Home => 0,
                    KeyCode::Char('G') | KeyCode::End => last,
                    KeyCode::Char('k') | KeyCode::Up => inbox.selected.saturating_sub(1),
                    _ => (inbox.selected + 1).min(last),
                };
                self.inbox_selection = inbox.rows.get(index).map(crate::inbox::Row::key);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(action @ ('x' | 'u')) => {
                let inbox = self.inbox();
                if let Some(row) = inbox.rows.get(inbox.selected) {
                    return self.confirm_run_control(row.run.clone(), action == 'x');
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Enter | KeyCode::Char('d' | 'v') => {
                let inbox = self.inbox();
                let Some(row) = inbox.rows.get(inbox.selected) else {
                    return UpdateOutcome::handled(Vec::new());
                };
                let run = row.run.id.clone();
                let at = if let Some(decision) = row.decision {
                    StartsAt::Decision(Some(decision.id.clone()))
                } else if row.section == crate::inbox::Section::Receipt {
                    StartsAt::Receipt {
                        verifies: key.code == KeyCode::Char('v'),
                    }
                } else {
                    StartsAt::Reading
                };
                self.inbox_selection = Some(row.key());
                self.open_run(&run, at)
            }
            KeyCode::Char('s') => self.open_new_run(),
            KeyCode::Char('r') => {
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                UpdateOutcome::handled(vec![
                    Effect::ListRuns { all: true },
                    Effect::GetMergeQueueStatus,
                    Effect::ListInitiatives,
                    Effect::GetDaemonStatus,
                ])
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn undo_filter(&mut self) {
        self.run_filter.set(self.prior_filter_text.clone());
        (self.inbox_selection, self.selected_run_id) = self.prior_selection.clone();
        self.filter_active = false;
        self.sync_selected_run_after_filter();
    }

    fn handle_runs_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.filter_active {
            return match key.code {
                KeyCode::Enter => {
                    self.filter_active = false;
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Esc => {
                    self.undo_filter();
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
                KeyCode::Char('P') => UpdateOutcome::handled(vec![Effect::PruneRuns {
                    include_finished: false,
                    dry_run: true,
                }]),
                KeyCode::Char('g') => self.grant_or_choose(),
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
                foreground: None,
            },
            KeyCode::Char(' ') | KeyCode::Char('.') => self.open_space_menu(),
            KeyCode::Esc if !self.run_filter.is_empty() && self.work_tab == WorkTab::Runs => {
                self.run_filter.clear();
                self.sync_selected_run_after_filter();
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('t' | 'i') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let half = isize::try_from((self.viewport.1 / 2).max(4)).unwrap_or(4);
                self.move_work_cursor(half);
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let half = isize::try_from((self.viewport.1 / 2).max(4)).unwrap_or(4);
                self.move_work_cursor(-half);
                UpdateOutcome::handled(self.preview_fetch_effects_for_selected())
            }
            KeyCode::Char('/') if self.work_tab == WorkTab::Runs => {
                self.prior_selection = (self.inbox_selection.clone(), self.selected_run_id.clone());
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
            KeyCode::Char('s') => self.open_new_run(),
            KeyCode::Enter => match self.work_tab {
                WorkTab::Runs => match self.selected_run().map(|run| run.id.clone()) {
                    Some(run) => self.open_run(&run, StartsAt::Reading),
                    None => UpdateOutcome::handled(Vec::new()),
                },
                WorkTab::Queue => {
                    if let Some(item) = self
                        .merge_queue
                        .as_ref()
                        .and_then(|q| q.items.get(self.selected_queue_item))
                    {
                        if let Ok(run_id) = RunId::parse(&item.run_id) {
                            return self.open_run(&run_id, StartsAt::Reading);
                        }
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                WorkTab::Initiatives => UpdateOutcome::handled(vec![Effect::ListInitiatives]),
            },
            KeyCode::Char('d') if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    if run.status == RunStatus::Waiting {
                        return self.open_the_decision_of(&run);
                    }
                    self.notice = Some("Selected run has no waiting decision.".to_string());
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(action @ ('x' | 'u')) if self.work_tab == WorkTab::Runs => {
                if let Some(run) = self.selected_run().cloned() {
                    return self.confirm_run_control(run, action == 'x');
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
                    if run.status.is_live() {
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
            KeyCode::Char('r') => {
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                UpdateOutcome::handled(vec![
                    Effect::ListRuns { all: true },
                    Effect::GetMergeQueueStatus,
                    Effect::ListInitiatives,
                    Effect::GetDaemonStatus,
                ])
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_settings_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if let Some(outcome) = self.owner_settings_key(key) {
            return outcome;
        }
        if let Some(outcome) = self.settings_field_key(key) {
            return outcome;
        }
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
                    let opened = self.new_runs.opened_name().map(str::to_owned);
                    let cfg = self.config_state_mut(scope);
                    if !cfg.source.is_empty() && !cfg.source.ends_with('\n') {
                        cfg.source.push('\n');
                    }
                    cfg.source.push_str(&line);
                    cfg.source.push('\n');
                    cfg.dirty = true;
                    let preview = cfg.rebuild_fields(scope, opened.as_deref());
                    UpdateOutcome::handled(preview.into_iter().collect())
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.settings_edit_line.clear();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Left => {
                    self.settings_edit_line.move_left();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Right => {
                    self.settings_edit_line.move_right();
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

        let half_page = usize::from((self.viewport.1 / 2).max(4));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pending_workflow_edit = None;
                self.pending_config_edit = None;
                if self.settles_new_run {
                    if self.project_config.saving
                        || self.person_config.saving
                        || self.owners.draft.saving
                    {
                        self.notice = Some(
                            "Wait for the save to finish before rechecking this launch.".into(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if self.project_config.dirty
                        || self.person_config.dirty
                        || self.owners.has_drafts()
                    {
                        self.notice =
                            Some("Draft preserved. The check uses saved settings.".into());
                    }
                    return self.return_to_new_run();
                }
                if let Some(reads) = self.back_from_choosing() {
                    return UpdateOutcome::handled(reads);
                }
                self.screen = ScreenId::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(c @ ('1'..='8')) => self.jump_cockpit_screen(c),
            KeyCode::Char('S') => UpdateOutcome::handled(Vec::new()),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Right | KeyCode::Left if self.settings_scope.named() => {
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left => {
                self.settings_scope = if matches!(key.code, KeyCode::BackTab | KeyCode::Left) {
                    self.settings_scope.next().next()
                } else {
                    self.settings_scope.next()
                };
                self.settings_scroll = 0;
                let scope = self.settings_scope;
                let mut effects = Vec::new();
                if !self.config_state(scope).loaded {
                    effects.push(self.fetch_effect_for_settings_scope(scope));
                } else if scope == SettingsScope::Project && self.project_config.revision.is_none()
                {
                    effects.extend(self.preview_project_init(None));
                }
                if scope != SettingsScope::Organization
                    && self.migrations.plan.is_none()
                    && !self.migrations.loading
                {
                    self.migrations.loading = true;
                    effects.push(Effect::LoadMigrationPlan);
                }
                UpdateOutcome::handled(effects)
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.settings_scroll = self.settings_scroll.saturating_add(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.settings_scroll = self.settings_scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.settings_scroll = self.settings_scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.settings_scroll = self.settings_scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                self.settings_scroll = self.settings_scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                self.settings_scroll = self.settings_scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.settings_scroll = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.settings_scroll = usize::MAX;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('e') => self.request_edit_settings(),
            KeyCode::Char('i') => {
                let scope = self.settings_scope;
                if scope == SettingsScope::Organization {
                    self.notice = Some("Organization policy is read-only in Settings.".to_string());
                    return UpdateOutcome::handled(Vec::new());
                }
                if self.connected_role.is_some() && !self.can_edit_settings() {
                    self.notice = Some(
                        "Admin role is required to edit configuration in Settings.".to_string(),
                    );
                    return UpdateOutcome::handled(Vec::new());
                }
                if !self.config_state(scope).loaded {
                    return UpdateOutcome::handled(vec![
                        self.fetch_effect_for_settings_scope(scope)
                    ]);
                }
                if !self.can_edit_settings() {
                    self.notice = Some(
                        "Admin role is required to edit configuration in Settings.".to_string(),
                    );
                    return UpdateOutcome::handled(Vec::new());
                }
                if self.config_state(scope).saving {
                    self.notice = Some(format!(
                        "Save in progress for {} config; wait for it to finish.",
                        scope.as_str()
                    ));
                    return UpdateOutcome::handled(Vec::new());
                }
                self.config_state_mut(scope).fields.advanced = true;
                self.editing_settings = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('w') => {
                let scope = self.settings_scope;
                if scope == SettingsScope::Organization {
                    self.notice = Some("Organization policy is read-only in Settings.".to_string());
                    return UpdateOutcome::handled(Vec::new());
                }
                if self.connected_role.is_some() && !self.is_admin() {
                    self.notice = Some(
                        "Admin role is required to save configuration in Settings.".to_string(),
                    );
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(owner) = self.active_editor_or_save_owner() {
                    self.notice = Some(format!(
                        "Finish or discard active {owner} before starting another save."
                    ));
                    return UpdateOutcome::handled(Vec::new());
                }
                if !self.config_state(scope).loaded {
                    return UpdateOutcome::handled(vec![
                        self.fetch_effect_for_settings_scope(scope)
                    ]);
                }
                if !self.is_admin() {
                    self.notice = Some(
                        "Admin role is required to save configuration in Settings.".to_string(),
                    );
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(lacks) = self.leeway_lacks() {
                    self.notice = Some(lacks);
                    return UpdateOutcome::handled(Vec::new());
                }
                let mut effects = match self.write_new_agent_profile() {
                    Ok(effects) => effects,
                    Err(lacks) => {
                        self.notice = Some(lacks);
                        return UpdateOutcome::handled(Vec::new());
                    }
                };
                let cfg = self.config_state(scope);
                let source = if cfg.source.trim().is_empty() {
                    "version: 1\n".to_string()
                } else {
                    cfg.source.clone()
                };
                let expected_revision = cfg.revision.clone();
                self.config_state_mut(scope).saving = true;
                self.previous_screen_before_editor = ScreenId::Settings;
                effects.push(Effect::CheckConfig {
                    scope,
                    source,
                    expected_revision,
                });
                UpdateOutcome::handled(effects)
            }
            KeyCode::Char('I') => {
                if self.settings_scope != SettingsScope::Project {
                    return UpdateOutcome::ignored();
                }
                if !self.project_config.loaded {
                    return UpdateOutcome::handled(vec![
                        self.fetch_effect_for_settings_scope(SettingsScope::Project)
                    ]);
                }
                if self.project_config.revision.is_some() {
                    self.notice =
                        Some("Project config already exists; use e or i to edit it.".to_string());
                    return UpdateOutcome::handled(Vec::new());
                }
                self.arm_project_init_confirm(None)
            }
            KeyCode::Char('M') => {
                let first_id = self
                    .advisory_config_migrations_for(self.settings_scope)
                    .first()
                    .map(|item| item.id.clone());
                let out = self.jump_cockpit_screen('M');
                if let Some(id) = first_id {
                    self.migrations.select_by_id(&id);
                }
                out
            }
            KeyCode::Char('r') => {
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                let scope = self.settings_scope;
                if scope != SettingsScope::Organization && self.config_state(scope).saving {
                    self.notice = Some(format!(
                        "Save in progress for {} config; wait for it to finish.",
                        scope.as_str()
                    ));
                    return UpdateOutcome::handled(Vec::new());
                }
                if scope != SettingsScope::Organization && self.config_state(scope).dirty {
                    self.lifecycle_confirm = Some(LifecycleConfirm {
                        title: format!("Discard {} edits", scope.as_str()),
                        consequence: format!(
                            "Discards unsaved inline edits for {} configuration and reloads from the daemon. Enter confirms, Esc cancels.",
                            scope.as_str()
                        ),
                        // Allocate the reload request id only on confirmation so cancelling never
                        // marks an outstanding post-save reload obsolete.
                        effect: Effect::GetConfig {
                            scope: Some(scope.as_str().to_string()),
                            req_id: 0,
                        },
                    });
                    return UpdateOutcome::handled(Vec::new());
                }
                let mut effects = vec![
                    self.fetch_effect_for_settings_scope(scope),
                    Effect::LoadMigrationPlan,
                ];
                if self.connection.resyncing || !self.connection.connected {
                    effects.push(Effect::ListRuns { all: true });
                }
                UpdateOutcome::handled(effects)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    /// Applies one daemon [`News`] response or live push event, returning any follow-up effects.
    pub fn apply_news(&mut self, news: News) -> Vec<Effect> {
        let from = self.screen;
        let mut effects = self.take_news(news);
        self.leave_screen(from);
        effects.extend(self.tell_the_runs_the_link());
        effects.extend(self.follow_agent_profiles());
        effects
    }

    fn take_news(&mut self, news: News) -> Vec<Effect> {
        let mut effects = Vec::new();
        match news {
            News::Settings { call, answer } => return self.settings_answer(call, answer),
            News::ConnectedRole(role) => {
                let was_admin = self.is_admin();
                let changed = self.connected_role != role;
                self.connected_role = role;
                if changed {
                    effects.extend(self.read_runs_as_the_role());
                    effects.extend(self.settings_access_changed());
                }
                if !self.is_admin() {
                    self.migrations.disarm_confirm();
                    if matches!(self.editing_field, Some(settings::Edit::Identity(_))) {
                        self.close_setting();
                        self.notice =
                            Some("Agent profile edit canceled. Admin access is required.".into());
                    }
                    if self
                        .lifecycle_confirm
                        .as_ref()
                        .is_some_and(|c| matches!(c.effect, Effect::InitProject { .. }))
                    {
                        self.lifecycle_confirm = None;
                    }
                }
                if !was_admin
                    && self.is_admin()
                    && self.screen == ScreenId::Settings
                    && self.settings_scope == SettingsScope::Project
                    && self.project_config.loaded
                    && self.project_config.revision.is_none()
                {
                    effects.extend(self.preview_project_init(None));
                }
                effects.extend(self.settle_new_run());
            }
            News::WorkflowUsageRead {
                screen,
                workflow,
                answer,
            } => self.take_workflow_usage(&screen, &workflow, answer),
            News::PreflightLoaded {
                screen,
                question,
                report,
            } => effects.extend(self.take_check(&screen, question, Ok(report))),
            News::PreflightFailed {
                screen,
                question,
                error,
            } => effects.extend(self.take_check(&screen, question, Err(error))),
            News::StartRunFailed { screen, error } => {
                effects.extend(self.take_refused_start(&screen, error));
            }
            News::ProjectInitPreviewed { project, view } => {
                self.init_previews
                    .insert(project, InitPreview::Ready(Box::new(view)));
            }
            News::ProjectInitialized { project, view } => {
                self.init_applying = false;
                self.clear_last_error_if(|source, _| {
                    matches!(source, Some(ErrorSource::ProjectInit))
                });
                self.notice = Some(format!(
                    "Initialized project config (starter provider {}, test {}).",
                    view.primary_provider, view.test_command
                ));
                if project.is_none() {
                    self.project_config.dirty = false;
                    effects.push(self.fetch_effect_for_settings_scope(SettingsScope::Project));
                }
                effects.push(Effect::GetProject {
                    project: project.clone(),
                });
                effects.push(Effect::ListWorkflows {
                    project: project.clone(),
                });
                effects.push(Effect::LoadMigrationPlan);
                self.init_previews
                    .insert(project, InitPreview::Ready(Box::new(view)));
                effects.extend(self.ask_new_run_again());
            }
            News::ProjectInitFailed {
                project,
                dry_run,
                error,
            } => {
                if dry_run {
                    self.init_previews.remove(&project);
                    self.notice = Some(format!(
                        "Project init preview failed: {}",
                        yunta_render::views::present_error(&error).inline_text()
                    ));
                } else {
                    self.init_applying = false;
                    self.set_last_error_for(ErrorSource::ProjectInit, error);
                }
            }
            News::MigrationPlanLoaded(plan) => {
                self.migrations.loading = false;
                self.migrations.error = None;
                self.clear_last_error_if(|source, err| {
                    matches!(source, Some(ErrorSource::Migration))
                        || err.rule.as_deref()
                            == Some(yunta_protocol::error::rule::MIGRATION_REQUIRED)
                });
                let items_changed = self
                    .migrations
                    .plan
                    .as_ref()
                    .is_some_and(|prev| prev.items != plan.items);
                if items_changed {
                    self.migrations.disarm_confirm();
                }
                if plan.items.is_empty() {
                    self.migrations.selected = 0;
                    self.migrations.preview_scroll = 0;
                    self.migrations.horizontal_pan = 0;
                } else {
                    self.migrations.selected = self.migrations.selected.min(plan.items.len() - 1);
                }
                self.migrations.plan = Some(plan);
            }
            News::MigrationsApplied(result) => {
                self.migrations.applying = false;
                self.migrations.disarm_confirm();
                self.migrations.error = None;
                self.clear_last_error_if(|source, err| {
                    matches!(source, Some(ErrorSource::Migration))
                        || err.rule.as_deref()
                            == Some(yunta_protocol::error::rule::MIGRATION_REQUIRED)
                });
                let count = result.applied.len();
                let noun = if count == 1 {
                    "migration"
                } else {
                    "migrations"
                };
                let touched_config = result
                    .applied
                    .iter()
                    .any(|item| item.domain == MigrationDomain::ConfigYaml);
                let cleared = result.maintenance_cleared;
                let remaining = result.remaining.len();
                let apply_ok = result.ok;
                self.notice = Some(if cleared {
                    format!("Applied {count} {noun}; Maintenance Mode cleared.")
                } else if remaining > 0 {
                    let rem_noun = if remaining == 1 { "item" } else { "items" };
                    format!("Applied {count} {noun}; {remaining} {rem_noun} remaining.")
                } else if !apply_ok {
                    format!("Applied {count} {noun}; remaining migration checks need review.")
                } else {
                    format!("Applied {count} {noun}.")
                });
                self.migrations.last_result = Some(result);
                self.migrations.loading = true;
                effects.push(Effect::GetDaemonStatus);
                effects.push(Effect::LoadMigrationPlan);
                if touched_config {
                    self.project_config.dirty = false;
                    effects.push(self.fetch_effect_for_settings_scope(SettingsScope::Project));
                    if self.person_config.loaded {
                        self.person_config.dirty = false;
                        effects.push(self.fetch_effect_for_settings_scope(SettingsScope::Person));
                    }
                    if !cleared {
                        effects.push(Effect::ListWorkflows { project: None });
                    }
                    effects.extend(self.ask_new_run_again());
                }
            }
            News::MigrationFailed(err) => {
                self.migrations.loading = false;
                self.migrations.applying = false;
                self.migrations.disarm_confirm();
                self.migrations.error = Some(err.clone());
                self.set_last_error_for(ErrorSource::Migration, err);
            }
            News::ProviderModelsLoaded { refresh, lists } => {
                self.clear_last_error_if(|source, _| {
                    matches!(source, Some(ErrorSource::ProviderModels))
                });
                effects.extend(self.take_model_lists(refresh, &lists));
            }
            News::ProviderModelsFailed { refresh, error } => {
                self.model_lists_failed(refresh);
                let migrates = error.code == ErrorCode::Unavailable
                    && error.rule.as_deref() == Some("migration_required");
                if !migrates {
                    self.model_lists_error =
                        Some(yunta_render::views::present_error(&error).inline_text());
                    self.set_last_error_for(ErrorSource::ProviderModels, error);
                }
            }
            News::ProviderQuotasRead { refresh, answer } => {
                effects.extend(self.take_quotas(refresh, answer));
            }
            News::ProviderPricesRead { refresh, answer } => {
                effects.extend(self.take_prices(refresh, answer));
            }
            News::ProviderProbed { provider, result } => {
                self.provider_probes
                    .insert(provider, ProviderProbe::Answered(result));
            }
            News::ProviderProbeFailed { provider, error } => {
                self.provider_probes.insert(
                    provider,
                    ProviderProbe::Failed(yunta_render::views::present_error(&error).inline_text()),
                );
            }
            News::RunsLoaded(runs) => {
                self.connection.connected = true;
                self.clear_last_error_if(|source, err| {
                    matches!(source, Some(ErrorSource::Generic) | None) && is_connection_error(err)
                });
                let mut existing_by_id: BTreeMap<RunId, RunView> =
                    self.runs.drain(..).map(|r| (r.id.clone(), r)).collect();
                let mut merged = BTreeMap::<RunId, RunView>::new();
                for mut incoming in runs {
                    self.connection.last_revision =
                        self.connection.last_revision.max(incoming.revision);
                    let key = incoming.id.clone();
                    let prev = merged.remove(&key).or_else(|| existing_by_id.remove(&key));
                    if let Some(known) = prev.as_ref() {
                        crate::inbox::carry_permissions(&known.decisions, &mut incoming.decisions);
                    }
                    let newest = prev
                        .filter(|row| row.progress() > incoming.progress())
                        .unwrap_or(incoming);
                    merged.insert(key, newest);
                }
                let merged: Vec<_> = merged.into_values().collect();
                let live_ids: BTreeSet<RunId> = merged.iter().map(|r| r.id.clone()).collect();
                self.verifications.retain(|rid, _| live_ids.contains(rid));
                self.run_graphs.retain(|rid, _| live_ids.contains(rid));
                self.run_graph_revisions
                    .retain(|rid, _| live_ids.contains(rid));
                self.in_flight_run_graphs
                    .retain(|rid| live_ids.contains(rid));
                self.runs = merged;
                self.list_opened_runs();
                self.sync_selected_run_after_filter();
                effects.extend(self.preview_fetch_effects_for_selected());
            }
            News::ProjectsLoaded(projects) => self.take_projects(projects),
            News::ProjectLoaded { project, view } => {
                effects.extend(self.take_project(project.as_deref(), &view));
            }
            News::ProjectRunsLoaded { project, runs } => self.take_project_runs(&project, &runs),
            News::WorkflowsLoaded { project, workflows } => {
                effects.extend(self.take_workflows(project.as_deref(), &workflows));
                if project.is_none() {
                    self.workflows = workflows;
                }
            }
            News::WorkflowLoaded(wf) => {
                if let Some(recovery) = &mut self.editor_recovery {
                    if matches!(&recovery.target, EditorTarget::Workflow { name, .. } if name == &wf.name)
                        && recovery.conflict_notice.is_some()
                    {
                        recovery.expected_revision = Some(wf.revision.clone());
                        recovery.conflict_notice = None;
                        recovery.editor_error = None;
                        recovery.ready_to_save = true;
                        self.notice = Some(format!(
                            "Refreshed revision for {}.yaml (unsaved edits preserved; press w to save or e to review).",
                            wf.name
                        ));
                    }
                }
                let edit_requested = self
                    .pending_workflow_edit
                    .as_deref()
                    .is_some_and(|n| n == wf.name);
                if edit_requested {
                    self.pending_workflow_edit = None;
                    self.previous_screen_before_editor = self.screen;
                    self.pending_editor = Some(EditorRequest {
                        target: EditorTarget::Workflow {
                            name: wf.name.clone(),
                            place: wf.place.clone(),
                        },
                        label: format!("{}.yaml", wf.name),
                        initial_source: wf.source.clone(),
                        expected_revision: Some(wf.revision.clone()),
                        jump_line: None,
                        save_unchanged: false,
                    });
                }
            }
            News::WorkflowGraphLoaded {
                run_id,
                graph,
                revision,
            } => {
                self.in_flight_run_graphs.remove(&run_id);
                let listed = self.runs.iter().find(|run| run.id == run_id);
                let live_rev = listed.map(|run| run.revision);
                let wf_name = graph.workflow.clone();
                if let Some(snap_rev) = revision {
                    // Enforce monotonic graph revisions regardless of whether `live_rev` is
                    // cached yet, and keep at most one follow-up refresh in flight when behind.
                    if self
                        .run_graph_revisions
                        .get(&run_id)
                        .is_none_or(|&prev| snap_rev >= prev)
                    {
                        self.run_graph_revisions.insert(run_id.clone(), snap_rev);
                        self.run_graphs.insert(run_id.clone(), graph);
                    }
                    if live_rev.is_some_and(|live| snap_rev < live) {
                        if let Some(eff) = self.request_run_graph_if_idle(&wf_name, &run_id) {
                            effects.push(eff);
                        }
                    }
                } else if !self.run_graph_revisions.contains_key(&run_id) {
                    // Unverified graph response (`revision: None`): NEVER stamp `live_rev` into
                    // `run_graph_revisions` and never overwrite a verified cached graph.
                    self.run_graphs.insert(run_id, graph);
                }
            }
            News::PracticeCompleted {
                root,
                result,
                next_root,
            } => {
                let open = self.practice_prompt && self.screen == ScreenId::Inbox;
                self.practice_prompt = false;
                self.practice = next_root;
                match result {
                    Ok(run) => {
                        self.clear_last_error_if(|source, _| {
                            matches!(source, Some(ErrorSource::Practice))
                        });
                        self.notice = Some(format!("Practice project in {}", root.display()));
                        self.upsert_run(run.clone());
                        if open {
                            self.inbox_selection = Some(self.run_row(&run).key());
                            effects.extend(self.open_the_decision_of(&run).effects);
                        }
                    }
                    Err(err) => self.set_last_error_for(ErrorSource::Practice, err),
                }
            }
            News::RunStarted {
                screen,
                run,
                warnings,
            } => effects.extend(self.take_started_run(&screen, &run, warnings)),
            News::RunAnswered {
                run_id,
                call,
                answer,
            } => effects.extend(self.take_run_answer(&run_id, call, answer)),
            News::RunUpdated(run) => {
                let run_id = run.id.clone();
                let rev = run.revision;
                effects.extend(self.tell_the_run_moved(&run));
                if self.upsert_run(run.clone()) {
                    let is_selected = self.screen != ScreenId::Run
                        && self.work_tab == WorkTab::Runs
                        && self.selected_run_id.as_ref() == Some(&run_id);
                    // Keep the previous graph rendered while refreshing, and cap to one
                    // in-flight graph fetch per run so fast updates never pile up requests.
                    if is_selected && self.run_graph_revisions.get(&run_id) != Some(&rev) {
                        if let Some(eff) = self.request_run_graph_if_idle(&run.workflow, &run_id) {
                            effects.push(eff);
                        }
                    }
                }
            }
            News::RunDeleted(run_id) => {
                self.forget_run(&run_id);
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
                            title: format!("Prune {}", counted(count, "closed run", "closed runs")),
                            consequence: format!(
                                "Prune preview found {}. Press Enter to apply prune, Esc to cancel.",
                                counted(count, "eligible run", "eligible runs")
                            ),
                            effect: Effect::PruneRuns {
                                include_finished: false,
                                dry_run: false,
                            },
                        });
                    }
                } else {
                    self.last_prune_preview = None;
                    self.notice = Some(format!(
                        "Pruned {}.",
                        counted(res.deleted_runs.len(), "run", "runs")
                    ));
                    effects.push(Effect::ListRuns { all: true });
                }
            }
            News::RunRefused { run_id, error } => {
                self.tell_about_run(
                    &run_id,
                    yunta_render::views::present_error(&error).inline_text(),
                );
            }
            News::RunResumed(resumed) => {
                let run_id = resumed.run.id.clone();
                let goes_on = goes_on_lines(resumed.model.as_ref(), &resumed.warnings);
                effects.extend(self.apply_news(News::RunUpdated(resumed.run)));
                if !goes_on.is_empty() {
                    self.tell_about_run(&run_id, goes_on.join("\n"));
                }
            }
            News::GrantPreviewed { run_id, answer } => {
                // A refusal leaves the menu on the dialog, which says why it cannot grant.
                if let Ok(proposal) = answer {
                    self.quick_grant_proposed(run_id, *proposal);
                }
            }
            News::RunGranted(granted) => {
                let run_id = granted.run.id.clone();
                effects.extend(self.apply_news(News::RunUpdated(granted.run)));
                self.tell_about_run(&run_id, granted.granted);
            }
            News::DecisionRequested {
                run_id,
                revision,
                mut decisions,
            } => {
                self.connection.last_revision = self.connection.last_revision.max(revision);
                let held = self.runs.iter().find(|run| run.id == run_id);
                if let Some(held) = held.filter(|run| revision >= run.revision) {
                    crate::inbox::carry_permissions(&held.decisions, &mut decisions);
                    let run = RunView {
                        decisions,
                        revision,
                        ..held.clone()
                    };
                    self.replace_run(run);
                }
            }
            News::VoiceReceived(msg) => effects.extend(self.tell_the_run_heard(msg)),
            News::DaemonStatus(status) => {
                let was_in_maintenance = self.is_in_maintenance();
                self.daemon_status = Some(status);
                let now_in_maintenance = self.is_in_maintenance();
                if !was_in_maintenance && now_in_maintenance {
                    if self
                        .last_error
                        .as_ref()
                        .is_some_and(|e| e.rule.as_deref() == Some("migration_required"))
                    {
                        self.clear_last_error();
                    }
                    let busy_input = self.is_typing_mode()
                        || self.lifecycle_confirm.is_some()
                        || self.palette.open
                        || self.show_help
                        || self.screen == ScreenId::EditorDiagnostics;
                    if self.screen == ScreenId::NewRun {
                        // The screen says it itself, beside what the person wrote.
                        effects.extend(self.settle_new_run());
                    } else if self.screen == ScreenId::Run {
                        // So does the window of a run, over its keys.
                    } else if busy_input {
                        self.notice = Some(
                            "Daemon entered Maintenance Mode; finish editing and press M to open Migrations."
                                .to_string(),
                        );
                    } else {
                        self.space_chord = false;
                        self.pending_g_prefix = false;
                        self.screen = ScreenId::Migrations;
                        self.notice = Some(
                            "Daemon is in Maintenance Mode; review pending migrations.".to_string(),
                        );
                    }
                    let needs_plan = self
                        .migrations
                        .plan
                        .as_ref()
                        .is_none_or(|p| !p.maintenance_mode);
                    if needs_plan && !self.migrations.loading {
                        self.migrations.loading = true;
                        effects.push(Effect::LoadMigrationPlan);
                    }
                } else if was_in_maintenance && !now_in_maintenance {
                    if self
                        .last_error
                        .as_ref()
                        .is_some_and(|e| e.rule.as_deref() == Some("migration_required"))
                    {
                        self.clear_last_error();
                    }
                    self.migrations.disarm_confirm();
                    if !self
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.ends_with("Maintenance Mode cleared."))
                    {
                        self.notice =
                            Some("Maintenance Mode cleared; workspace refreshed.".to_string());
                    }
                    effects.extend(self.workspace_refresh_effects());
                    effects.push(Effect::LoadMigrationPlan);
                    if self.screen == ScreenId::Settings {
                        effects.push(self.fetch_effect_for_settings_scope(self.settings_scope));
                    }
                    effects.extend(self.ask_new_run_again());
                }
            }
            News::ProvidersLoaded(providers) => {
                self.providers = providers;
                for cfg in [&mut self.person_config, &mut self.project_config]
                    .into_iter()
                    .chain(self.owners.drafts_mut())
                {
                    let agent_profiles = &mut cfg.fields.agent_profiles.settings;
                    agent_profiles.providers_read(&self.providers);
                }
                let last = self.provider_ids().len().saturating_sub(1);
                self.selected_provider = self.selected_provider.min(last);
            }
            News::MergeQueueLoaded(queue) => self.show_merge_queue(queue),
            News::ProjectQueueChanged { project, queue } => {
                if let Some(held) = self.merge_queue.clone() {
                    self.show_merge_queue(held.with_project(&project, queue));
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
            News::SettingsPreviewed {
                scope,
                generation,
                result,
            } => {
                let cfg = self.config_state_mut(scope);
                if cfg.fields.generation == generation {
                    match result {
                        Ok(preview) if preview.source == cfg.source => cfg.fields.resolve(preview),
                        Err(err) => {
                            cfg.fields.preview_error =
                                Some(yunta_render::views::present_error(&err).inline_text())
                        }
                        _ => {}
                    }
                    effects.extend(self.open_awaited_list(scope, true));
                }
            }
            News::ConfigLoaded {
                scope,
                source,
                revision,
                req_id,
            } => {
                let target_scope = scope.unwrap_or(self.settings_scope);
                if self.editing_settings && target_scope == self.settings_scope {
                    return effects;
                }
                {
                    let opened = self.new_runs.opened_name().map(str::to_owned);
                    let cfg = self.config_state_mut(target_scope);
                    if req_id < cfg.latest_req_id {
                        // Obsolete response from an older request; drop regardless of arrival order.
                        return effects;
                    }
                    cfg.loaded = true;
                    let is_post_save_reload = cfg
                        .save_reload_req_id
                        .is_some_and(|min_req| req_id >= min_req);
                    if is_post_save_reload {
                        cfg.save_reload_req_id = None;
                        let ack_source = cfg.last_saved_source.take();
                        if !cfg.dirty {
                            cfg.revision = revision.clone();
                            cfg.source = source.clone();
                        } else if ack_source.as_deref() == Some(source.as_str()) {
                            // Server revision corresponds to our own acknowledged save while the
                            // operator already started a new post-ack draft: advance CAS revision.
                            cfg.revision = revision.clone();
                        }
                    } else if !cfg.dirty {
                        cfg.revision = revision.clone();
                        cfg.source = source.clone();
                    }
                    effects.extend(cfg.rebuild_fields(target_scope, opened.as_deref()));
                }
                effects.extend(self.open_awaited_list(target_scope, false));
                if let Some(recovery) = &mut self.editor_recovery {
                    if matches!(recovery.target, EditorTarget::Config { scope: s } if s == target_scope)
                        && recovery.conflict_notice.is_some()
                        && self.awaiting_conflict_reload == Some((target_scope, req_id))
                    {
                        self.awaiting_conflict_reload = None;
                        recovery.expected_revision = revision.clone();
                        recovery.conflict_notice = None;
                        recovery.editor_error = None;
                        recovery.ready_to_save = true;
                        self.notice = Some(format!(
                            "Refreshed revision for {} config (unsaved edits preserved; press w to save or e to review).",
                            target_scope.as_str()
                        ));
                    }
                }
                if target_scope == SettingsScope::Project && revision.is_none() {
                    effects.extend(self.preview_project_init(None));
                }
                if self.pending_config_edit == Some(target_scope) {
                    self.pending_config_edit = None;
                    if self.is_admin() {
                        self.previous_screen_before_editor = ScreenId::Settings;
                        self.pending_editor = Some(EditorRequest {
                            target: EditorTarget::Config {
                                scope: target_scope,
                            },
                            label: format!("{}.config.yaml", target_scope.as_str()),
                            initial_source: if source.is_empty() {
                                "version: 1\n".to_string()
                            } else {
                                source
                            },
                            expected_revision: revision,
                            jump_line: None,
                            save_unchanged: false,
                        });
                    } else {
                        self.notice = Some(
                            "Admin role is required to edit configuration in Settings.".to_string(),
                        );
                    }
                }
            }
            News::PolicyStatusLoaded(policy_status) => {
                // What the projects used is painted over the document of the policy.
                let document = PolicyStatusView {
                    today: None,
                    this_month: None,
                    ..(*policy_status).clone()
                };
                let summary = serde_json::to_string_pretty(&document)
                    .unwrap_or_else(|_| format!("active: {}", policy_status.active));
                self.org_config.loaded = true;
                self.org_config.dirty = false;
                self.org_config.revision = policy_status.key_id.clone();
                self.org_config.source = summary;
                self.org_policy = Some(policy_status);
            }
            News::ConfigSaved {
                scope,
                saved_source,
            } => {
                self.clear_last_error_if(
                    |source, _| matches!(source, Some(ErrorSource::ConfigSave(s)) if *s == scope),
                );
                let matches_recovery = self.editor_recovery.as_ref().is_some_and(|r| {
                    matches!(r.target, EditorTarget::Config { scope: s } if s == scope)
                        && r.source == saved_source
                });
                if matches_recovery {
                    self.editor_recovery = None;
                    self.awaiting_conflict_reload = None;
                    if self.screen == ScreenId::EditorDiagnostics {
                        self.screen = self.previous_screen_before_editor;
                    }
                }
                let reload_req_id = self.alloc_config_req_id(scope);
                {
                    let cfg = self.config_state_mut(scope);
                    cfg.saving = false;
                    cfg.source = saved_source.clone();
                    cfg.dirty = false;
                    cfg.save_reload_req_id = Some(reload_req_id);
                    cfg.last_saved_source = Some(saved_source);
                }
                self.notice = Some(format!("Saved {} configuration.", scope.as_str()));
                effects.push(Effect::GetConfig {
                    scope: Some(scope.as_str().to_string()),
                    req_id: reload_req_id,
                });
                effects.push(Effect::LoadMigrationPlan);
            }
            News::ConfigChecked {
                scope,
                source,
                expected_revision,
                report,
            } => {
                if report.ok {
                    effects.push(Effect::SaveConfig {
                        scope,
                        source,
                        expected_revision,
                    });
                } else {
                    self.config_state_mut(scope).saving = false;
                    let diags =
                        enrich_config_daemon_diagnostics(&source, scope, &report.diagnostics);
                    let can_replace = self.editor_recovery.as_ref().is_none_or(
                        |r| matches!(r.target, EditorTarget::Config { scope: s } if s == scope),
                    );
                    if can_replace {
                        self.editor_recovery = Some(EditorRecoveryState {
                            target: EditorTarget::Config { scope },
                            label: format!("{}.config.yaml", scope.as_str()),
                            source,
                            expected_revision,
                            diagnostics: diags,
                            editor_error: None,
                            conflict_notice: None,
                            ready_to_save: false,
                            confirm_discard: false,
                            scroll: 0,
                        });
                        if self.screen != ScreenId::EditorDiagnostics {
                            self.previous_screen_before_editor = self.screen;
                        }
                        self.palette.open = false;
                        self.screen = ScreenId::EditorDiagnostics;
                    } else {
                        self.notice = Some(format!(
                            "Check failed for {} config; resolve active recovery buffer first.",
                            scope.as_str()
                        ));
                    }
                }
            }
            News::ConfigSaveConflict { scope, message } => {
                self.config_state_mut(scope).saving = false;
                let can_replace = self.editor_recovery.as_ref().is_none_or(
                    |r| matches!(r.target, EditorTarget::Config { scope: s } if s == scope),
                );
                if !can_replace {
                    self.set_last_error_for(
                        ErrorSource::ConfigSave(scope),
                        ProtocolError::new(
                            yunta_protocol::error::ErrorCode::Conflict,
                            Some("revision_conflict"),
                            format!(
                                "Save conflict on {} config; active recovery buffer preserved.",
                                scope.as_str()
                            ),
                        ),
                    );
                } else {
                    self.clear_last_error_if(|source, _| {
                        matches!(source, Some(ErrorSource::ConfigSave(s)) if *s == scope)
                    });
                    let (source, expected_revision) = self
                        .editor_recovery
                        .as_ref()
                        .filter(
                            |r| matches!(r.target, EditorTarget::Config { scope: s } if s == scope),
                        )
                        .map(|r| (r.source.clone(), r.expected_revision.clone()))
                        .unwrap_or_else(|| {
                            let cfg = self.config_state(scope);
                            (cfg.source.clone(), cfg.revision.clone())
                        });
                    self.awaiting_conflict_reload = None;
                    self.editor_recovery = Some(EditorRecoveryState {
                        target: EditorTarget::Config { scope },
                        label: format!("{}.config.yaml", scope.as_str()),
                        source,
                        expected_revision,
                        diagnostics: Vec::new(),
                        editor_error: None,
                        conflict_notice: Some(format!(
                            "Save conflict on {} config: {message}",
                            scope.as_str()
                        )),
                        ready_to_save: false,
                        confirm_discard: false,
                        scroll: 0,
                    });
                    if self.screen != ScreenId::EditorDiagnostics {
                        self.previous_screen_before_editor = self.screen;
                    }
                    self.palette.open = false;
                    self.screen = ScreenId::EditorDiagnostics;
                }
            }
            News::WorkflowChecked {
                name,
                place,
                source,
                expected_revision,
                report,
            } => {
                if report.ok {
                    effects.push(Effect::SaveWorkflow {
                        name,
                        place,
                        source,
                        expected_revision,
                    });
                } else {
                    if self.saving_workflow.as_deref() == Some(name.as_str()) {
                        self.saving_workflow = None;
                    }
                    let diags = enrich_workflow_daemon_diagnostics(&source, &report.diagnostics);
                    let can_replace = self.editor_recovery.as_ref().is_none_or(|r| {
                        matches!(&r.target, EditorTarget::Workflow { name: n, .. } if n == &name)
                    });
                    if can_replace {
                        self.editor_recovery = Some(EditorRecoveryState {
                            target: EditorTarget::Workflow {
                                name: name.clone(),
                                place,
                            },
                            label: format!("{name}.yaml"),
                            source,
                            expected_revision,
                            diagnostics: diags,
                            editor_error: None,
                            conflict_notice: None,
                            ready_to_save: false,
                            confirm_discard: false,
                            scroll: 0,
                        });
                        self.palette.open = false;
                        self.screen = ScreenId::EditorDiagnostics;
                    } else {
                        self.notice = Some(format!(
                            "Check failed for {name}.yaml; resolve active recovery buffer first."
                        ));
                    }
                }
            }
            News::WorkflowSaved(saved) => {
                self.clear_last_error_if(|source, _| {
                    matches!(source, Some(ErrorSource::WorkflowSave(name)) if name == &saved.name)
                });
                if self.saving_workflow.as_deref() == Some(saved.name.as_str()) {
                    self.saving_workflow = None;
                }
                let matches_recovery = self.editor_recovery.as_ref().is_some_and(|r| {
                    matches!(&r.target, EditorTarget::Workflow { name, .. } if name == &saved.name)
                });
                if matches_recovery {
                    self.editor_recovery = None;
                    if self.screen == ScreenId::EditorDiagnostics {
                        self.screen = self.previous_screen_before_editor;
                    }
                }
                self.notice = Some(format!(
                    "Saved {}.yaml (rev {}).",
                    saved.name,
                    saved.revision.get(..8).unwrap_or(&saved.revision)
                ));
                effects.push(Effect::ListWorkflows { project: None });
                effects.extend(self.ask_new_run_again());
            }
            News::WorkflowSaveConflict { name, message } => {
                if self.saving_workflow.as_deref() == Some(name.as_str()) {
                    self.saving_workflow = None;
                }
                // The buffer being saved stays as the recovery of its own workflow until the save
                // settles, so a conflict finds the edits there.
                let own = |recovery: &&mut EditorRecoveryState| matches!(&recovery.target, EditorTarget::Workflow { name: n, .. } if *n == name);
                match self.editor_recovery.as_mut() {
                    Some(recovery) if own(&recovery) => {
                        recovery.diagnostics.clear();
                        recovery.editor_error = None;
                        recovery.conflict_notice =
                            Some(format!("Save conflict on {name}.yaml: {message}"));
                        recovery.ready_to_save = false;
                        recovery.confirm_discard = false;
                        recovery.scroll = 0;
                        self.clear_last_error_if(|source, _| {
                            matches!(source, Some(ErrorSource::WorkflowSave(n)) if n == &name)
                        });
                        self.palette.open = false;
                        self.screen = ScreenId::EditorDiagnostics;
                    }
                    Some(_) => {
                        self.set_last_error_for(
                            ErrorSource::WorkflowSave(name.clone()),
                            ProtocolError::new(
                                yunta_protocol::error::ErrorCode::Conflict,
                                Some("revision_conflict"),
                                format!(
                                    "Save conflict on {name}.yaml; active recovery buffer preserved."
                                ),
                            ),
                        );
                    }
                    None => {
                        self.set_last_error_for(
                            ErrorSource::WorkflowSave(name.clone()),
                            ProtocolError::new(
                                yunta_protocol::error::ErrorCode::Conflict,
                                Some("revision_conflict"),
                                format!("Save conflict on {name}.yaml: {message}"),
                            ),
                        );
                    }
                }
            }
            News::MetricsSummaryLoaded(summary) => {
                self.health.policy_disabled = None;
                self.health.summary = Some(*summary);
            }
            News::MetricsPolicyDisabled(reason) => {
                self.health.summary = None;
                self.health.policy_disabled = Some(reason);
            }
            News::MetricsFlakyLoaded(tests) => {
                self.health.flaky = tests;
            }
            News::KnowledgeSourcesLoaded(sources) => {
                self.knowledge.sources = sources;
                if !self.knowledge.sources.is_empty() {
                    self.knowledge.selected_source = self
                        .knowledge
                        .selected_source
                        .min(self.knowledge.sources.len() - 1);
                } else {
                    self.knowledge.selected_source = 0;
                }
            }
            News::KnowledgeSearchLoaded { hits, .. } => {
                self.knowledge.hits = hits;
                self.knowledge.selected_hit = 0;
            }
            News::KnowledgeSynced(count) => {
                let noun = if count == 1 { "pin" } else { "pins" };
                self.notice = Some(format!("Synced {count} knowledge {noun}."));
                effects.push(Effect::ListKnowledgeSources);
            }
            News::LearningProposalsLoaded(proposals) => {
                self.knowledge.proposals = proposals;
                if !self.knowledge.proposals.is_empty() {
                    self.knowledge.selected_proposal = self
                        .knowledge
                        .selected_proposal
                        .min(self.knowledge.proposals.len() - 1);
                } else {
                    self.knowledge.selected_proposal = 0;
                }
            }
            News::LearningProposalDismissed(id) => {
                self.notice = Some(format!("Dismissed proposal {id}."));
                effects.push(Effect::ListLearningProposals);
            }
            News::PacksLoaded { global, packs } => {
                if global {
                    self.global_packs = packs;
                } else {
                    self.project_packs = packs;
                }
                self.rebuild_merged_packs();
            }
            News::ConnectionChanged {
                connected,
                resyncing,
                detail,
            } => {
                let was_resyncing = self.connection.resyncing;
                let was_connected = self.connection.connected;
                self.connection.connected = connected;
                self.connection.resyncing = resyncing;
                self.connection.detail = detail;
                if !connected || resyncing {
                    self.lifecycle_confirm = None;
                    self.migrations.disarm_confirm();
                    self.in_flight_run_graphs.clear();
                } else if (was_resyncing || !was_connected) && !self.is_in_maintenance() {
                    effects.extend(self.refresh_effects_for_active_screen());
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
            News::EditorSaveFailed {
                label,
                scope,
                error,
            } => {
                if let Some(target_scope) = scope {
                    if self.pending_config_edit == Some(target_scope) {
                        self.pending_config_edit = None;
                    }
                    self.config_state_mut(target_scope).saving = false;
                } else {
                    if self
                        .pending_workflow_edit
                        .as_deref()
                        .is_some_and(|name| format!("{name}.yaml") == label)
                    {
                        self.pending_workflow_edit = None;
                    }
                    if self
                        .saving_workflow
                        .as_deref()
                        .is_some_and(|name| format!("{name}.yaml") == label)
                    {
                        self.saving_workflow = None;
                    }
                }
                let mut matched = false;
                if let Some(recovery) = &mut self.editor_recovery {
                    let matches_target = match (&recovery.target, scope) {
                        (EditorTarget::Config { scope: rec_scope }, Some(err_scope)) => {
                            *rec_scope == err_scope
                        }
                        (EditorTarget::Workflow { name, .. }, None) => {
                            recovery.label == label || format!("{name}.yaml") == label
                        }
                        _ => false,
                    };
                    if matches_target {
                        matched = true;
                        let presented = yunta_render::views::present_error(&error).inline_text();
                        recovery.editor_error =
                            Some(format!("Save failed for {label}: {presented}"));
                        if recovery.conflict_notice.is_none() {
                            recovery.ready_to_save = true;
                        }
                        self.palette.open = false;
                        self.screen = ScreenId::EditorDiagnostics;
                    }
                }
                if !matched {
                    let source = match scope {
                        Some(s) => ErrorSource::ConfigSave(s),
                        None => ErrorSource::WorkflowSave(
                            label.strip_suffix(".yaml").unwrap_or(&label).to_string(),
                        ),
                    };
                    self.set_last_error_for(source, error);
                }
            }
            News::Error(err) => {
                self.pending_workflow_edit = None;
                self.pending_config_edit = None;
                self.in_flight_run_graphs.clear();
                if err.rule.as_deref() == Some("decode_response") {
                    self.migrations.loading = false;
                    self.migrations.applying = false;
                    self.init_applying = false;
                }
                if err.code == ErrorCode::Unavailable
                    && err.rule.as_deref() == Some("migration_required")
                {
                    if self.daemon_status.is_none() {
                        self.notice = Some(
                            "Daemon requires migrations; press M to inspect Migrations."
                                .to_string(),
                        );
                        if !self.migrations.loading {
                            self.migrations.loading = true;
                            effects.push(Effect::GetDaemonStatus);
                            effects.push(Effect::LoadMigrationPlan);
                        }
                    } else if !self.is_in_maintenance() {
                        effects.push(Effect::GetDaemonStatus);
                        effects.push(Effect::LoadMigrationPlan);
                    }
                } else {
                    self.set_last_error(err);
                }
            }
        }
        effects
    }

    /// Puts `run` in the place of what the list had of it, and tells a person who is elsewhere of
    /// a limit it reached.
    fn replace_run(&mut self, run: RunView) {
        let Some(slot) = self.runs.iter_mut().find(|held| held.id == run.id) else {
            return;
        };
        // The window of the run says it itself.
        if self.screen != ScreenId::Run || !self.run_screens.shows(&run.id) {
            let reached = crate::inbox::limit_notice(slot, &run, self.now);
            self.notice = reached.or(self.notice.take());
        }
        *slot = run;
    }

    /// Puts `run` on the list. One older than the one there changes nothing, says so and returns
    /// `false`.
    fn upsert_run(&mut self, mut run: RunView) -> bool {
        self.connection.last_revision = self.connection.last_revision.max(run.revision);
        if let Some(slot) = self.runs.iter().find(|r| r.id == run.id) {
            if run.progress() < slot.progress() {
                self.connection.stale_notice =
                    Some(format!("Ignored stale snapshot for {}.", run.id.short_id()));
                return false;
            }
            crate::inbox::carry_permissions(&slot.decisions, &mut run.decisions);
            self.replace_run(run);
        } else {
            self.runs.push(run);
        }
        self.connection.stale_notice = None;
        self.sync_selected_run_after_filter();
        true
    }

    /// The cursor stays on its item, wherever that goes in the queue.
    fn show_merge_queue(&mut self, queue: MergeQueueStatusView) {
        let held = self.merge_queue.as_ref();
        let on = held.and_then(|held| held.items.get(self.selected_queue_item));
        let of_the_cursor = on.and_then(|on| {
            let mut items = queue.items.iter();
            items.position(|item| item.item_id == on.item_id)
        });
        let last = queue.items.len().saturating_sub(1);
        self.selected_queue_item =
            of_the_cursor.unwrap_or_else(|| self.selected_queue_item.min(last));
        self.merge_queue = Some(queue);
    }

    fn sync_selected_run_after_filter(&mut self) {
        if self.screen == ScreenId::Inbox {
            let inbox = self.inbox();
            self.inbox_selection = inbox.rows.get(inbox.selected).map(crate::inbox::Row::key);
        }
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

    fn request_run_graph_if_idle(&mut self, workflow: &str, run_id: &RunId) -> Option<Effect> {
        if self.in_flight_run_graphs.insert(run_id.clone()) {
            Some(Effect::GetWorkflowGraph {
                workflow: workflow.to_string(),
                run_id: run_id.clone(),
            })
        } else {
            None
        }
    }

    fn preview_fetch_effects_for_selected(&mut self) -> Vec<Effect> {
        // Reading another run would move what the terminal follows away from the one on display.
        if self.work_tab != WorkTab::Runs || self.screen == ScreenId::Run {
            return Vec::new();
        }
        let Some((run_id, workflow, revision)) = self
            .selected_run()
            .map(|r| (r.id.clone(), r.workflow.clone(), r.revision))
        else {
            return Vec::new();
        };
        if self.run_graphs.contains_key(&run_id)
            && self.run_graph_revisions.get(&run_id) == Some(&revision)
        {
            return Vec::new();
        }
        self.request_run_graph_if_idle(&workflow, &run_id)
            .into_iter()
            .collect()
    }

    fn rebuild_merged_packs(&mut self) {
        let mut merged = self.project_packs.clone();
        let mut seen: BTreeSet<(String, String)> = merged
            .iter()
            .map(|p| (p.publisher.clone(), p.name.clone()))
            .collect();
        self.global_pack_keys.clear();
        for pack in &self.global_packs {
            let key = (pack.publisher.clone(), pack.name.clone());
            if seen.insert(key.clone()) {
                self.global_pack_keys.insert(key);
                merged.push(pack.clone());
            }
        }
        self.packs = merged;
        if !self.packs.is_empty() {
            self.selected_pack = self.selected_pack.min(self.packs.len() - 1);
        } else {
            self.selected_pack = 0;
        }
    }

    fn list_packs_effects(&self) -> Vec<Effect> {
        let mut effs = vec![Effect::ListPacks { global: false }];
        if self.target_label == "local" {
            effs.push(Effect::ListPacks { global: true });
        }
        effs
    }

    fn refresh_effects_for_active_screen(&mut self) -> Vec<Effect> {
        match self.screen {
            ScreenId::Health => vec![Effect::GetMetricsSummary, Effect::GetMetricsFlaky],
            ScreenId::Knowledge => {
                vec![Effect::ListKnowledgeSources, Effect::ListLearningProposals]
            }
            ScreenId::Packs => self.list_packs_effects(),
            ScreenId::Providers => self.read_providers(),
            ScreenId::Daemon | ScreenId::Migrations => {
                vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan]
            }
            ScreenId::Settings if self.owners.menu.is_some() || self.settings_scope.named() => {
                self.refresh_owner_settings()
            }
            ScreenId::Settings => vec![
                self.fetch_effect_for_settings_scope(self.settings_scope),
                Effect::LoadMigrationPlan,
            ],
            ScreenId::NewRun => self.refresh_new_run(),
            _ => Vec::new(),
        }
    }

    fn workspace_refresh_effects(&mut self) -> Vec<Effect> {
        let mut effects = vec![
            Effect::ListRuns { all: true },
            Effect::GetProject { project: None },
            Effect::ListWorkflows { project: None },
            Effect::GetProviderStatus,
            Effect::GetMergeQueueStatus,
            Effect::ListInitiatives,
        ];
        effects.extend(self.model_lists_wanted());
        effects
    }

    pub(crate) fn open_palette(&mut self) {
        self.space_chord = false;
        self.pending_g_prefix = false;
        self.palette.open = true;
        self.palette.query.clear();
        self.palette.selected = 0;
    }

    pub(crate) fn open_help(&mut self) {
        self.space_chord = false;
        self.pending_g_prefix = false;
        self.show_help = true;
        self.help_scroll = 0;
    }

    /// Whether something over the screen takes the keys, so the text cursor is not the screen's.
    pub(crate) const fn is_covered(&self) -> bool {
        self.palette.open
            || self.show_help
            || self.lifecycle_confirm.is_some()
            || self.practice_prompt
            || self.error_scroll.is_some()
    }

    /// The file the action waiting for confirmation writes, while there is one to read.
    pub(crate) fn starter_config(&self) -> Option<&str> {
        let Effect::InitProject { project } = &self.lifecycle_confirm.as_ref()?.effect else {
            return None;
        };
        match self.init_previews.get(project)? {
            InitPreview::Ready(preview) => Some(&preview.config_yaml),
            InitPreview::Loading => None,
        }
    }

    /// Asks to confirm the starter config of `project`, with what it writes on display.
    fn arm_project_init_confirm(&mut self, project: Option<String>) -> UpdateOutcome {
        if !self.is_admin() {
            self.notice = Some("Ask a project Admin to initialize .yunta/config.yaml.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        if self.init_applying {
            self.notice = Some("Project initialization is already in progress.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        let effects = self.preview_project_init(project.clone());
        let consequence = if let Some(InitPreview::Ready(preview)) =
            self.init_previews.get(&project)
        {
            let providers = if preview.detected_providers.is_empty() {
                preview.primary_provider.clone()
            } else {
                preview.detected_providers.join(", ")
            };
            format!(
                "Writes .yunta/config.yaml with starter providers [{providers}] and test {}. Enter confirms, Esc cancels.",
                preview.test_command
            )
        } else {
            "Writes starter .yunta/config.yaml using detected local providers and test command. Enter confirms, Esc cancels."
                .to_string()
        };
        self.lifecycle_confirm = Some(LifecycleConfirm {
            title: "Initialize project config".to_string(),
            consequence,
            effect: Effect::InitProject { project },
        });
        self.starter_config_scroll = 0;
        UpdateOutcome::handled(effects.into_iter().collect())
    }

    fn open_settings_scope(&mut self, scope: SettingsScope) -> UpdateOutcome {
        if scope.named() {
            return UpdateOutcome::handled(self.refresh_owner_settings());
        }
        if !self.navigate_to_settings() {
            return UpdateOutcome::handled(Vec::new());
        }
        self.owners.menu = None;
        self.settings_scope = scope;
        self.settings_scroll = 0;
        let mut effects = vec![
            self.fetch_effect_for_settings_scope(scope),
            Effect::LoadMigrationPlan,
        ];
        if scope == SettingsScope::Project
            && self.project_config.loaded
            && self.project_config.revision.is_none()
        {
            effects.extend(self.preview_project_init(None));
        }
        UpdateOutcome::handled(effects)
    }

    fn confirm_run_control(&mut self, run: RunView, stop: bool) -> UpdateOutcome {
        // by hand: what a person can do next
        let (action, detail, effect) = match (stop, run.status) {
            (true, status) if status.is_live() => (
                "Stop",
                "Stop the run and keep its history.",
                Effect::StopRun {
                    run_id: run.id.clone(),
                },
            ),
            (false, RunStatus::Stopped) => (
                same_model_button(&run),
                "Continue this run on the same base.",
                Effect::ResumeRun {
                    run_id: run.id.clone(),
                },
            ),
            _ => {
                self.notice = Some("This action is unavailable for the current run state.".into());
                return UpdateOutcome::handled(Vec::new());
            }
        };
        if !self.can(effect.method()) || !self.is_live() || self.is_in_maintenance() {
            self.notice = Some("Check your access and connection before changing the run.".into());
            return UpdateOutcome::handled(Vec::new());
        }
        self.lifecycle_confirm = Some(LifecycleConfirm {
            title: format!("{action} {}", run.workflow),
            consequence: format!("{}  {detail} Enter confirms, Esc cancels.", run.id),
            effect,
        });
        UpdateOutcome::handled(Vec::new())
    }

    fn alloc_config_req_id(&mut self, scope: SettingsScope) -> u64 {
        self.next_config_req_id = self.next_config_req_id.saturating_add(1);
        let req_id = self.next_config_req_id;
        self.config_state_mut(scope).latest_req_id = req_id;
        req_id
    }

    fn fetch_effect_for_settings_scope(&mut self, scope: SettingsScope) -> Effect {
        match scope {
            SettingsScope::Shared | SettingsScope::Registration => self.read_settings_draft(),
            SettingsScope::Organization => Effect::GetPolicyStatus,
            SettingsScope::Person | SettingsScope::Project => {
                let req_id = self.alloc_config_req_id(scope);
                Effect::GetConfig {
                    scope: Some(scope.as_str().to_string()),
                    req_id,
                }
            }
        }
    }

    fn navigate_to_settings(&mut self) -> bool {
        if self.owners.draft.saving {
            self.notice = Some("Wait for the settings save to finish.".into());
            return false;
        }
        self.screen = ScreenId::Settings;
        true
    }

    /// Takes any pending external `$EDITOR` request queued by an operator action.
    pub fn take_pending_editor_request(&mut self) -> Option<EditorRequest> {
        self.pending_editor.take()
    }

    /// Processes the outcome of a foreground `$VISUAL`/`$EDITOR` session, either
    /// returning cleanly if untouched, presenting span diagnostics on invalid YAML
    /// or non-zero exit, or dispatching `workflow.check` / `config.check` before CAS save.
    pub fn apply_editor_outcome(&mut self, outcome: EditorOutcome) -> Vec<Effect> {
        if let Some(effects) = self.accept_settings_source(&outcome) {
            return effects;
        }
        match outcome {
            EditorOutcome::Unchanged { label } => {
                self.notice = Some(format!("No changes made to {label}."));
                Vec::new()
            }
            EditorOutcome::Failed {
                target,
                label,
                source,
                expected_revision,
                message,
            } => {
                if self
                    .editor_recovery
                    .as_ref()
                    .is_some_and(|r| r.target != target)
                {
                    self.notice = Some(format!(
                        "Editor failed for {label}; active recovery buffer preserved."
                    ));
                    return Vec::new();
                }
                let conflict_notice = self
                    .editor_recovery
                    .as_ref()
                    .filter(|r| r.target == target)
                    .and_then(|r| r.conflict_notice.clone());
                let ready_to_save = conflict_notice.is_none();
                self.editor_recovery = Some(EditorRecoveryState {
                    target,
                    label,
                    source,
                    expected_revision,
                    diagnostics: Vec::new(),
                    editor_error: Some(message),
                    conflict_notice,
                    ready_to_save,
                    confirm_discard: false,
                    scroll: 0,
                });
                self.screen = ScreenId::EditorDiagnostics;
                Vec::new()
            }
            EditorOutcome::Edited {
                target,
                label,
                source,
                expected_revision,
                local_diagnostics,
            } => {
                if self.project_config.saving
                    || self.person_config.saving
                    || self.saving_workflow.is_some()
                {
                    self.notice = Some(
                        "Save already in progress; wait for it to finish before submitting edits."
                            .to_string(),
                    );
                    return Vec::new();
                }
                if self
                    .editor_recovery
                    .as_ref()
                    .is_some_and(|r| r.target != target)
                {
                    self.notice = Some(format!(
                        "Active recovery buffer owns editor state; resolve or discard it before editing {label}."
                    ));
                    return Vec::new();
                }
                if !local_diagnostics.is_empty() {
                    self.editor_recovery = Some(EditorRecoveryState {
                        target,
                        label,
                        source,
                        expected_revision,
                        diagnostics: local_diagnostics,
                        editor_error: None,
                        conflict_notice: None,
                        ready_to_save: false,
                        confirm_discard: false,
                        scroll: 0,
                    });
                    self.palette.open = false;
                    self.screen = ScreenId::EditorDiagnostics;
                    return Vec::new();
                }
                // Retain recovery buffer while daemon checks and performs CAS save so 409 conflicts
                // and transient RPC failures never lose edits.
                self.editor_recovery = Some(EditorRecoveryState {
                    target: target.clone(),
                    label,
                    source: source.clone(),
                    expected_revision: expected_revision.clone(),
                    diagnostics: Vec::new(),
                    editor_error: None,
                    conflict_notice: None,
                    ready_to_save: false,
                    confirm_discard: false,
                    scroll: 0,
                });
                match target {
                    EditorTarget::Workflow { name, place } => {
                        self.saving_workflow = Some(name.clone());
                        vec![Effect::CheckWorkflow {
                            name,
                            place,
                            source,
                            expected_revision,
                        }]
                    }
                    EditorTarget::Config { scope } => {
                        self.config_state_mut(scope).saving = true;
                        vec![Effect::CheckConfig {
                            scope,
                            source,
                            expected_revision,
                        }]
                    }
                }
            }
        }
    }

    /// Computes the four-quadrant Health metric rows backed by one unified numeric bucket array per row.
    #[must_use]
    pub fn health_metric_rows(&self) -> Vec<HealthMetricRow> {
        self.health.build_rows(&self.runs)
    }

    /// Computes `nucleo-matcher` ranked command palette items for the current query.
    #[must_use]
    pub fn palette_candidates(&self) -> Vec<PaletteItem> {
        let mut all = vec![
            PaletteItem {
                category: "view",
                label: "Runs".to_string(),
                hint: "1".to_string(),
                action: PaletteAction::OpenRuns,
            },
            PaletteItem {
                category: "view",
                label: "Merge Queue".to_string(),
                hint: "2".to_string(),
                action: PaletteAction::OpenQueue,
            },
            PaletteItem {
                category: "view",
                label: "Packs".to_string(),
                hint: "3".to_string(),
                action: PaletteAction::OpenPacks,
            },
            PaletteItem {
                category: "view",
                label: "Health".to_string(),
                hint: "4".to_string(),
                action: PaletteAction::OpenHealth,
            },
            PaletteItem {
                category: "view",
                label: "Knowledge".to_string(),
                hint: "5".to_string(),
                action: PaletteAction::OpenKnowledge,
            },
            PaletteItem {
                category: "view",
                label: "Initiatives".to_string(),
                hint: "6".to_string(),
                action: PaletteAction::OpenInitiatives,
            },
            PaletteItem {
                category: "view",
                label: "Providers".to_string(),
                hint: "7".to_string(),
                action: PaletteAction::OpenProviders,
            },
            PaletteItem {
                category: "view",
                label: "Daemon Status".to_string(),
                hint: "8".to_string(),
                action: PaletteAction::OpenDaemon,
            },
            PaletteItem {
                category: "view",
                label: "Migrations".to_string(),
                hint: "M".to_string(),
                action: PaletteAction::OpenMigrations,
            },
            PaletteItem {
                category: "view",
                label: "Settings".to_string(),
                hint: "S".to_string(),
                action: PaletteAction::OpenSettings,
            },
            PaletteItem {
                category: "settings",
                label: "Agents · shared defaults".to_string(),
                hint: "S A".to_string(),
                action: PaletteAction::OpenAgents,
            },
            PaletteItem {
                category: "settings",
                label: "Delivery · provider".to_string(),
                hint: "S D".to_string(),
                action: PaletteAction::OpenDelivery,
            },
            PaletteItem {
                category: "settings",
                label: "Projects · exceptions and accounts".to_string(),
                hint: "S P".to_string(),
                action: PaletteAction::OpenProjects,
            },
            PaletteItem {
                category: "view",
                label: "Inbox".to_string(),
                hint: "t".to_string(),
                action: PaletteAction::OpenInbox,
            },
            PaletteItem {
                category: "action",
                label: "New run".to_string(),
                hint: "s".to_string(),
                action: PaletteAction::OpenNewRun,
            },
            PaletteItem {
                category: "action",
                label: "Edit workflow YAML in $EDITOR".to_string(),
                hint: "e".to_string(),
                action: PaletteAction::EditActiveWorkflow,
            },
            PaletteItem {
                category: "action",
                label: "Edit config YAML in $EDITOR".to_string(),
                hint: "e".to_string(),
                action: PaletteAction::EditActiveConfig,
            },
            PaletteItem {
                category: "action",
                label: "Preview prune closed runs".to_string(),
                hint: "Space P".to_string(),
                action: PaletteAction::PreviewPrune,
            },
            PaletteItem {
                category: "action",
                label: "Sync knowledge sources".to_string(),
                hint: "s".to_string(),
                action: PaletteAction::SyncKnowledge,
            },
            PaletteItem {
                category: "action",
                label: "Toggle Active / All runs".to_string(),
                hint: "a".to_string(),
                action: PaletteAction::ToggleAllRuns,
            },
            PaletteItem {
                category: "action",
                label: "Refresh daemon snapshots".to_string(),
                hint: "r".to_string(),
                action: PaletteAction::RefreshAll,
            },
        ];
        for run in &self.runs {
            if run.status == RunStatus::Waiting {
                let held = run.named_decision().and_then(|held| held.can_resolve);
                all.push(PaletteItem {
                    category: "decide",
                    label: format!("Review {} ({})", run.id.short_id(), run.workflow),
                    hint: Answerer::of(held).word(Mark::NeedsYou).to_string(),
                    action: PaletteAction::OpenWaitingDecision(run.id.clone()),
                });
            }
            all.push(PaletteItem {
                category: "run",
                label: format!(
                    "{} {} ({})",
                    run.id.short_id(),
                    run.workflow,
                    yunta_render::views::run_word(run)
                ),
                hint: run.id.short_id().to_string(),
                action: PaletteAction::OpenRun(run.id.clone()),
            });
        }
        let order = fuzzy_rank(self.palette.query.as_str(), &all, |item| {
            format!("{} {} {}", item.category, item.label, item.hint)
        });
        order
            .into_iter()
            .filter_map(|idx| all.get(idx).cloned())
            .collect()
    }

    fn jump_cockpit_screen(&mut self, key: char) -> UpdateOutcome {
        self.pending_workflow_edit = None;
        self.pending_config_edit = None;
        match key {
            '1' => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Runs;
                UpdateOutcome::handled(Vec::new())
            }
            '2' => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Queue;
                UpdateOutcome::handled(vec![Effect::GetMergeQueueStatus])
            }
            '3' => {
                self.screen = ScreenId::Packs;
                UpdateOutcome::handled(self.list_packs_effects())
            }
            '4' => {
                self.screen = ScreenId::Health;
                UpdateOutcome::handled(vec![Effect::GetMetricsSummary, Effect::GetMetricsFlaky])
            }
            '5' => {
                self.screen = ScreenId::Knowledge;
                UpdateOutcome::handled(vec![
                    Effect::ListKnowledgeSources,
                    Effect::ListLearningProposals,
                ])
            }
            '6' => {
                self.screen = ScreenId::Runs;
                self.work_tab = WorkTab::Initiatives;
                UpdateOutcome::handled(vec![Effect::ListInitiatives])
            }
            '7' => {
                self.screen = ScreenId::Providers;
                self.providers_detail_scroll = 0;
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                UpdateOutcome::handled(self.read_providers())
            }
            '8' => {
                self.screen = ScreenId::Daemon;
                UpdateOutcome::handled(vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan])
            }
            'M' => {
                self.screen = ScreenId::Migrations;
                self.migrations.loading = true;
                UpdateOutcome::handled(vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan])
            }
            'S' => self.open_settings_scope(self.settings_scope),
            _ => UpdateOutcome::ignored(),
        }
    }

    fn active_editor_or_save_owner(&self) -> Option<String> {
        if self.project_config.saving {
            Some("project config save".to_string())
        } else if self.person_config.saving {
            Some("person config save".to_string())
        } else if let Some(workflow) = &self.saving_workflow {
            Some(format!("workflow save for {workflow}.yaml"))
        } else if self.pending_editor.is_some()
            || self.pending_config_edit.is_some()
            || self.pending_workflow_edit.is_some()
        {
            Some("pending external editor session".to_string())
        } else {
            self.editor_recovery
                .as_ref()
                .map(|recovery| format!("recovery for {}", recovery.label))
        }
    }

    fn request_edit_active_workflow(&mut self) -> UpdateOutcome {
        if let Some(owner) = self.active_editor_or_save_owner() {
            self.notice = Some(format!(
                "Finish or discard active {owner} before opening the editor."
            ));
            return UpdateOutcome::handled(Vec::new());
        }
        let shown = self.new_runs.current().run.workflow().map(str::to_string);
        let first = || self.workflows.first().map(|workflow| workflow.name.clone());
        if let Some(name) = shown.or_else(first) {
            return self.edit_workflow_of_new_run(&name);
        }
        self.notice = Some("No workflow available to edit.".to_string());
        UpdateOutcome::handled(Vec::new())
    }

    fn request_edit_workflow_by_name(&mut self, name: &str) -> UpdateOutcome {
        if let Some(owner) = self.active_editor_or_save_owner() {
            self.notice = Some(format!(
                "Finish or discard active {owner} before opening the editor."
            ));
            return UpdateOutcome::handled(Vec::new());
        }
        self.pending_workflow_edit = Some(name.to_string());
        UpdateOutcome::handled(vec![Effect::GetWorkflow {
            name: name.to_string(),
        }])
    }

    fn request_edit_settings(&mut self) -> UpdateOutcome {
        let scope = self.settings_scope;
        if scope == SettingsScope::Organization {
            self.notice = Some("Organization policy is read-only in Settings.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        if self.connected_role.is_some() && !self.can_edit_settings() {
            self.notice =
                Some("Admin role is required to edit configuration in Settings.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        if let Some(owner) = self.active_editor_or_save_owner() {
            self.notice = Some(format!(
                "Finish or discard active {owner} before opening the editor."
            ));
            return UpdateOutcome::handled(Vec::new());
        }
        let cfg = self.config_state(scope).clone();
        if !cfg.loaded {
            if scope.named() {
                self.notice = Some("Press e after the settings finish loading.".into());
                return UpdateOutcome::handled(vec![self.read_settings_draft()]);
            }
            self.pending_config_edit = Some(scope);
            return UpdateOutcome::handled(vec![self.fetch_effect_for_settings_scope(scope)]);
        }
        if !self.can_edit_settings() {
            self.notice =
                Some("Admin role is required to edit configuration in Settings.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        self.previous_screen_before_editor = ScreenId::Settings;
        self.pending_editor = Some(EditorRequest {
            target: EditorTarget::Config { scope },
            label: format!("{}.config.yaml", scope.as_str()),
            initial_source: if cfg.source.is_empty() {
                "version: 1\n".to_string()
            } else {
                cfg.source
            },
            expected_revision: cfg.revision,
            jump_line: None,
            save_unchanged: false,
        });
        UpdateOutcome::handled(Vec::new())
    }

    fn handle_palette_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let candidates = self.palette_candidates();
        match key.code {
            KeyCode::Esc => {
                self.palette.open = false;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Down => {
                if !candidates.is_empty() {
                    self.palette.selected =
                        (self.palette.selected + 1).min(candidates.len().saturating_sub(1));
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Up => {
                self.palette.selected = self.palette.selected.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if !candidates.is_empty() {
                    self.palette.selected =
                        (self.palette.selected + 1).min(candidates.len().saturating_sub(1));
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.palette.selected = self.palette.selected.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.palette.query.clear();
                self.palette.selected = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Backspace => {
                self.palette.query.backspace();
                self.palette.selected = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Left => {
                self.palette.query.move_left();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Right => {
                self.palette.query.move_right();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Enter => {
                self.palette.open = false;
                let Some(item) = candidates.get(self.palette.selected).cloned() else {
                    return UpdateOutcome::handled(Vec::new());
                };
                self.execute_palette_action(item.action)
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.palette.query.insert_char(c);
                self.palette.selected = 0;
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::handled(Vec::new()),
        }
    }

    fn execute_palette_action(&mut self, action: PaletteAction) -> UpdateOutcome {
        if self.screen == ScreenId::EditorDiagnostics && self.editor_recovery.is_some() {
            self.notice = Some(
                "Resolve or discard the active editor recovery buffer before switching screens."
                    .to_string(),
            );
            return UpdateOutcome::handled(Vec::new());
        }
        match action {
            PaletteAction::OpenRuns => self.jump_cockpit_screen('1'),
            PaletteAction::OpenQueue => self.jump_cockpit_screen('2'),
            PaletteAction::OpenPacks => self.jump_cockpit_screen('3'),
            PaletteAction::OpenHealth => self.jump_cockpit_screen('4'),
            PaletteAction::OpenKnowledge => self.jump_cockpit_screen('5'),
            PaletteAction::OpenInitiatives => self.jump_cockpit_screen('6'),
            PaletteAction::OpenProviders => self.jump_cockpit_screen('7'),
            PaletteAction::OpenDaemon => self.jump_cockpit_screen('8'),
            PaletteAction::OpenMigrations => self.jump_cockpit_screen('M'),
            PaletteAction::OpenSettings => self.jump_cockpit_screen('S'),
            PaletteAction::OpenAgents => self.open_owner_section(settings::owners::Section::Agents),
            PaletteAction::OpenDelivery => {
                self.open_owner_section(settings::owners::Section::Delivery)
            }
            PaletteAction::OpenProjects => {
                self.open_owner_section(settings::owners::Section::Projects)
            }
            PaletteAction::OpenInbox => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            PaletteAction::OpenNewRun => self.open_new_run(),
            PaletteAction::OpenRun(run_id) => self.open_run(&run_id, StartsAt::Reading),
            PaletteAction::OpenWaitingDecision(run_id) => {
                match self.runs.iter().find(|r| r.id == run_id).cloned() {
                    Some(run) => self.open_the_decision_of(&run),
                    None => self.open_run(&run_id, StartsAt::Decision(None)),
                }
            }
            PaletteAction::ToggleAllRuns => {
                self.show_all_runs = !self.show_all_runs;
                self.sync_selected_run_after_filter();
                UpdateOutcome::handled(Vec::new())
            }
            PaletteAction::PreviewPrune => UpdateOutcome::handled(vec![Effect::PruneRuns {
                include_finished: false,
                dry_run: true,
            }]),
            PaletteAction::SyncKnowledge => {
                UpdateOutcome::handled(vec![Effect::SyncKnowledge { source_id: None }])
            }
            PaletteAction::EditActiveWorkflow => self.request_edit_active_workflow(),
            PaletteAction::EditActiveConfig => self.request_edit_settings(),
            PaletteAction::RefreshAll => {
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                let mut effects = self.workspace_refresh_effects();
                effects.push(Effect::GetDaemonStatus);
                effects.push(Effect::LoadMigrationPlan);
                UpdateOutcome::handled(effects)
            }
        }
    }

    fn handle_help_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('?' | 'q')) {
            self.show_help = false;
        } else {
            let max_scroll = crate::views::keymap_max_scroll(self, self.viewport.1);
            self.help_scroll = self
                .scrolled_row(self.help_scroll, key.code)
                .min(max_scroll);
        }
        UpdateOutcome::handled(Vec::new())
    }

    /// The overlay clamps the requested row to the last page at its current width.
    fn scrolled_row(&self, offset: usize, code: KeyCode) -> usize {
        let step = usize::from((self.viewport.1 / 2).max(4));
        match code {
            KeyCode::Char('j') | KeyCode::Down => offset.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => offset.saturating_sub(1),
            KeyCode::PageDown => offset.saturating_add(step),
            KeyCode::PageUp => offset.saturating_sub(step),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => usize::MAX,
            _ => offset,
        }
    }

    fn handle_health_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let total = self.health_metric_rows().len();
        match key.code {
            KeyCode::Esc if self.health.inspecting => {
                self.health.inspecting = false;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Esc | KeyCode::Char('q') => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if total > 0 {
                    self.health.selected_metric =
                        (self.health.selected_metric + 1).min(total.saturating_sub(1));
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.health.selected_metric = self.health.selected_metric.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Enter => {
                self.health.inspecting = !self.health.inspecting;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('b') => {
                self.health.use_block_fallback = !self.health.use_block_fallback;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => {
                let mut effs = vec![Effect::GetMetricsSummary, Effect::GetMetricsFlaky];
                if self.connection.resyncing || !self.connection.connected {
                    effs.push(Effect::ListRuns { all: true });
                }
                UpdateOutcome::handled(effs)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_knowledge_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.knowledge.searching {
            return match key.code {
                KeyCode::Esc => {
                    self.knowledge.searching = false;
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter => {
                    self.knowledge.searching = false;
                    let q = self.knowledge.query.as_str().trim().to_string();
                    if q.is_empty() {
                        return UpdateOutcome::handled(Vec::new());
                    }
                    self.knowledge.tab = KnowledgeTab::Search;
                    UpdateOutcome::handled(vec![Effect::SearchKnowledge { query: q }])
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.knowledge.query.clear();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Backspace => {
                    self.knowledge.query.backspace();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Left => {
                    self.knowledge.query.move_left();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Right => {
                    self.knowledge.query.move_right();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.knowledge.query.insert_char(c);
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                self.knowledge.tab = self.knowledge.tab.next();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('/') => {
                self.knowledge.tab = KnowledgeTab::Search;
                self.knowledge.searching = true;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                match self.knowledge.tab {
                    KnowledgeTab::Sources if !self.knowledge.sources.is_empty() => {
                        self.knowledge.selected_source = (self.knowledge.selected_source + 1)
                            .min(self.knowledge.sources.len() - 1);
                    }
                    KnowledgeTab::Search if !self.knowledge.hits.is_empty() => {
                        self.knowledge.selected_hit =
                            (self.knowledge.selected_hit + 1).min(self.knowledge.hits.len() - 1);
                    }
                    KnowledgeTab::Proposals if !self.knowledge.proposals.is_empty() => {
                        self.knowledge.selected_proposal = (self.knowledge.selected_proposal + 1)
                            .min(self.knowledge.proposals.len() - 1);
                    }
                    _ => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                match self.knowledge.tab {
                    KnowledgeTab::Sources => {
                        self.knowledge.selected_source =
                            self.knowledge.selected_source.saturating_sub(1);
                    }
                    KnowledgeTab::Search => {
                        self.knowledge.selected_hit = self.knowledge.selected_hit.saturating_sub(1);
                    }
                    KnowledgeTab::Proposals => {
                        self.knowledge.selected_proposal =
                            self.knowledge.selected_proposal.saturating_sub(1);
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('s') if self.knowledge.tab == KnowledgeTab::Sources => {
                let source_id = self
                    .knowledge
                    .sources
                    .get(self.knowledge.selected_source)
                    .map(|s| s.source_id.clone());
                UpdateOutcome::handled(vec![Effect::SyncKnowledge { source_id }])
            }
            KeyCode::Char('x') if self.knowledge.tab == KnowledgeTab::Proposals => {
                if let Some(prop) = self
                    .knowledge
                    .proposals
                    .get(self.knowledge.selected_proposal)
                {
                    return UpdateOutcome::handled(vec![Effect::DismissLearningProposal {
                        proposal_id: prop.proposal_id.clone(),
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => {
                let mut effs = vec![Effect::ListKnowledgeSources, Effect::ListLearningProposals];
                if self.connection.resyncing || !self.connection.connected {
                    effs.push(Effect::ListRuns { all: true });
                }
                UpdateOutcome::handled(effs)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_packs_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if self.settles_new_run => self.return_to_new_run(),
            KeyCode::Esc | KeyCode::Char('q') => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !self.packs.is_empty() {
                    self.selected_pack = (self.selected_pack + 1).min(self.packs.len() - 1);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_pack = self.selected_pack.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => {
                let mut effs = self.list_packs_effects();
                if self.connection.resyncing || !self.connection.connected {
                    effs.push(Effect::ListRuns { all: true });
                }
                UpdateOutcome::handled(effs)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    /// The provider on the cursor, unless its last probe is still running.
    fn provider_to_probe(&self) -> Option<String> {
        let ids = self.provider_ids();
        let provider = ids.get(self.selected_provider)?;
        let running = matches!(
            self.provider_probes.get(provider),
            Some(ProviderProbe::Running)
        );
        (!running && !self.is_in_maintenance()).then(|| provider.clone())
    }

    fn probe(&mut self, provider: String, turn: bool) -> UpdateOutcome {
        self.provider_probes
            .insert(provider.clone(), ProviderProbe::Running);
        self.providers_detail_scroll = 0;
        UpdateOutcome::handled(vec![Effect::ProbeProvider { provider, turn }])
    }

    fn handle_providers_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let total = self.provider_ids().len();
        let half_page = usize::from((self.viewport.1 / 2).max(4));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if self.settles_new_run => self.return_to_new_run(),
            KeyCode::Esc | KeyCode::Char('q') => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if total > 0 {
                    self.selected_provider = (self.selected_provider + 1).min(total - 1);
                    self.providers_detail_scroll = 0;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_provider = self.selected_provider.saturating_sub(1);
                self.providers_detail_scroll = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('J') => {
                self.providers_detail_scroll = self.providers_detail_scroll.saturating_add(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('K') => {
                self.providers_detail_scroll = self.providers_detail_scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                self.providers_detail_scroll =
                    self.providers_detail_scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                self.providers_detail_scroll =
                    self.providers_detail_scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('p') => match self.provider_to_probe() {
                Some(provider) => self.probe(provider, false),
                None => UpdateOutcome::handled(Vec::new()),
            },
            KeyCode::Char('T') => {
                self.lifecycle_confirm = self.provider_to_probe().map(|provider| {
                    LifecycleConfirm {
                        title: format!("Test {provider}"),
                        consequence: format!(
                            "Sends one test turn to {provider}. It uses tokens and may incur a charge. Enter confirms, Esc cancels."
                        ),
                        effect: Effect::ProbeProvider {
                            provider,
                            turn: true,
                        },
                    }
                });
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => {
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                let mut effs = vec![Effect::GetProviderStatus];
                effs.extend(self.look_for_new_models());
                effs.extend(self.refresh_plans_and_prices());
                if self.connection.resyncing || !self.connection.connected {
                    effs.push(Effect::ListRuns { all: true });
                }
                UpdateOutcome::handled(effs)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_daemon_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => {
                let mut effs = vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan];
                if !self.is_in_maintenance()
                    && (self.connection.resyncing || !self.connection.connected)
                {
                    effs.push(Effect::ListRuns { all: true });
                }
                UpdateOutcome::handled(effs)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_migrations_key(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
        if self.migrations.confirm.is_some() {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('n') => {
                    self.migrations.disarm_confirm();
                    self.notice = Some("Migration apply cancelled.".to_string());
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(confirm) = &mut self.migrations.confirm {
                        confirm.scroll_down();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(confirm) = &mut self.migrations.confirm {
                        confirm.scroll_up();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter => {
                    if is_repeat {
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if !self.is_admin() {
                        self.migrations.disarm_confirm();
                        self.notice = Some(
                            "Read-only access: ask an administrator to run `yunta migrate --apply`."
                                .to_string(),
                        );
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
                    if !self.connection.connected || self.connection.resyncing {
                        self.migrations.disarm_confirm();
                        self.notice = Some(
                            "Daemon offline or resyncing; confirmation disarmed until live state recovers."
                                .to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    let ready = self.migrations.confirm.as_ref().is_some_and(|c| c.read_all);
                    if !ready {
                        self.notice = Some(
                            "Scroll remaining consequences (j/Down) before confirming.".to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    let Some(confirm) = self.migrations.confirm.take() else {
                        return UpdateOutcome::handled(Vec::new());
                    };
                    self.migrations.applying = true;
                    self.migrations.error = None;
                    UpdateOutcome::handled(vec![Effect::ApplyMigrations {
                        ids: confirm.ids,
                        include_advisory: confirm.include_advisory,
                        expected_revisions: confirm.expected_revisions,
                    }])
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }

        let item_count = self
            .migrations
            .plan
            .as_ref()
            .map_or(0, |plan| plan.items.len());
        let half_page = usize::from((self.viewport.1 / 2).max(4));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if self.settles_new_run => self.return_to_new_run(),
            KeyCode::Esc | KeyCode::Char('q') => self.jump_cockpit_screen('1'),
            KeyCode::Char(c @ ('1'..='8' | 'S' | 'M')) => self.jump_cockpit_screen(c),
            KeyCode::Char('t') => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                self.migrations.focus_preview = !self.migrations.focus_preview;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if self.migrations.focus_preview || item_count <= 1 {
                    self.migrations.preview_scroll =
                        self.migrations.preview_scroll.saturating_add(1);
                } else {
                    self.migrations.selected =
                        (self.migrations.selected + 1).min(item_count.saturating_sub(1));
                    self.migrations.preview_scroll = 0;
                    self.migrations.horizontal_pan = 0;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if self.migrations.focus_preview || item_count <= 1 {
                    self.migrations.preview_scroll =
                        self.migrations.preview_scroll.saturating_sub(1);
                } else {
                    self.migrations.selected = self.migrations.selected.saturating_sub(1);
                    self.migrations.preview_scroll = 0;
                    self.migrations.horizontal_pan = 0;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('J') => {
                self.migrations.preview_scroll = self.migrations.preview_scroll.saturating_add(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('K') => {
                self.migrations.preview_scroll = self.migrations.preview_scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.migrations.preview_scroll =
                    self.migrations.preview_scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.migrations.preview_scroll =
                    self.migrations.preview_scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                self.migrations.preview_scroll =
                    self.migrations.preview_scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                self.migrations.preview_scroll =
                    self.migrations.preview_scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.migrations.pan_left();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('l') | KeyCode::Right => {
                self.migrations.pan_right();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('0') => {
                self.migrations.reset_pan();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('a') => self.arm_migration_apply_confirm(),
            KeyCode::Char('r') => {
                self.migrations.loading = true;
                UpdateOutcome::handled(vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan])
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn arm_migration_apply_confirm(&mut self) -> UpdateOutcome {
        if !self.is_admin() {
            self.notice = Some(
                "Admin role is required to apply migrations. Run: yunta migrate --apply"
                    .to_string(),
            );
            return UpdateOutcome::handled(Vec::new());
        }
        if self.migrations.applying {
            self.notice = Some("Migration apply is already in progress.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        let Some(plan) = &self.migrations.plan else {
            self.notice = Some("Migration plan is still loading.".to_string());
            return UpdateOutcome::handled(Vec::new());
        };
        if plan.items.is_empty() {
            self.notice = Some("No pending migrations to apply.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        let selected = self.migrations.selected_item();
        let target_blocking = self.is_in_maintenance()
            || selected.is_none_or(|item| item.severity == MigrationSeverity::Blocking);
        let chosen: Vec<&PendingMigrationView> = if target_blocking {
            plan.items
                .iter()
                .filter(|item| item.severity == MigrationSeverity::Blocking)
                .collect()
        } else {
            selected.into_iter().collect()
        };
        if chosen.is_empty() {
            self.notice = Some("No matching pending migrations selected.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        let include_advisory = !target_blocking;
        let ids: Vec<String> = chosen.iter().map(|item| item.id.clone()).collect();
        let mut expected_revisions = BTreeMap::new();
        let mut consequences = Vec::new();
        let count = chosen.len();
        let noun = if count == 1 {
            "migration"
        } else {
            "migrations"
        };
        consequences.push(format!(
            "Applying {count} {noun} ({}).",
            if include_advisory {
                "selected advisory"
            } else {
                "blocking"
            }
        ));
        for item in &chosen {
            if let Some(rev) = &item.expected_revision {
                expected_revisions.insert(item.id.clone(), rev.clone());
            }
            let backup_note = item.backup_path.as_deref().unwrap_or(match item.domain {
                MigrationDomain::StoreSchema | MigrationDomain::PolicyState => {
                    "auto 0600 local backup"
                }
                MigrationDomain::StoreProjections => "rebuilt from event log",
                MigrationDomain::ConfigYaml
                | MigrationDomain::WorkflowYaml
                | MigrationDomain::PacksLock => "CAS revision protected",
            });
            let rev_note = if item.reversible {
                "reversible"
            } else {
                "not automatically reversible"
            };
            consequences.push(format!(
                "{} -> {} ({rev_note}; backup: {backup_note}): {}",
                item.id, item.target, item.summary
            ));
        }
        if !expected_revisions.is_empty() {
            consequences.push(
                "Protected by compare-and-swap revision check; modified files are never overwritten."
                    .to_string(),
            );
        }
        self.migrations.confirm = Some(MigrationConfirmState::new(
            ids,
            include_advisory,
            expected_revisions,
            consequences,
            self.viewport,
        ));
        UpdateOutcome::handled(Vec::new())
    }

    fn handle_editor_diagnostics_key(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
        let Some(recovery) = self.editor_recovery.clone() else {
            self.screen = self.previous_screen_before_editor;
            return UpdateOutcome::handled(Vec::new());
        };
        let saving_label = match &recovery.target {
            EditorTarget::Config { scope } if self.config_state(*scope).saving => {
                Some(format!("{} config", scope.as_str()))
            }
            EditorTarget::Workflow { name, .. }
                if self.saving_workflow.as_deref() == Some(name.as_str()) =>
            {
                Some(format!("{name}.yaml"))
            }
            _ => None,
        };
        if recovery.confirm_discard {
            return match key.code {
                KeyCode::Enter => {
                    if is_repeat {
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if let Some(target_label) = saving_label {
                        self.notice = Some(format!(
                            "Save in progress for {target_label}; wait for it to finish before discarding."
                        ));
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if !self.terminal_focused {
                        self.notice = Some(
                            "Terminal unfocused; focus the window before confirming discard."
                                .to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if self.viewport.0 < MIN_FULL_COLS || self.viewport.1 < MIN_FULL_ROWS {
                        self.notice = Some(
                            "Terminal too small; resize to at least 60x24 before confirming discard."
                                .to_string(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    let discarded_target = self.editor_recovery.take().map(|r| r.target);
                    self.awaiting_conflict_reload = None;
                    self.screen = self.previous_screen_before_editor;
                    self.notice = Some("Discarded unsaved edits.".to_string());
                    let mut effects = Vec::new();
                    if let Some(EditorTarget::Config { scope }) = discarded_target {
                        let cfg = self.config_state_mut(scope);
                        cfg.dirty = false;
                        cfg.saving = false;
                        cfg.save_reload_req_id = None;
                        cfg.last_saved_source = None;
                        effects.push(self.fetch_effect_for_settings_scope(scope));
                    }
                    UpdateOutcome::handled(effects)
                }
                KeyCode::Esc | KeyCode::Char('n') => {
                    if let Some(r) = &mut self.editor_recovery {
                        r.confirm_discard = false;
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                _ => UpdateOutcome::handled(Vec::new()),
            };
        }
        match key.code {
            KeyCode::Char('e') => {
                if let Some(target_label) = saving_label {
                    self.notice = Some(format!(
                        "Save in progress for {target_label}; wait for it to finish."
                    ));
                    return UpdateOutcome::handled(Vec::new());
                }
                let jump_line = recovery.first_error_line();
                self.pending_editor = Some(EditorRequest {
                    target: recovery.target,
                    label: recovery.label,
                    initial_source: recovery.source,
                    expected_revision: recovery.expected_revision,
                    jump_line,
                    save_unchanged: recovery.conflict_notice.is_none()
                        && (recovery.ready_to_save || recovery.editor_error.is_some()),
                });
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('w')
                if recovery.conflict_notice.is_none()
                    && (recovery.ready_to_save || recovery.editor_error.is_some()) =>
            {
                if let Some(target_label) = saving_label {
                    self.notice = Some(format!("Save already in progress for {target_label}."));
                    return UpdateOutcome::handled(Vec::new());
                }
                let local_diagnostics = match &recovery.target {
                    EditorTarget::Workflow { .. } => {
                        crate::editor::extract_workflow_syntax_diagnostics(&recovery.source)
                    }
                    EditorTarget::Config { scope } => {
                        crate::editor::extract_config_span_diagnostics(&recovery.source, *scope)
                    }
                };
                let effects = self.apply_editor_outcome(EditorOutcome::Edited {
                    target: recovery.target,
                    label: recovery.label,
                    source: recovery.source,
                    expected_revision: recovery.expected_revision,
                    local_diagnostics,
                });
                UpdateOutcome::handled(effects)
            }
            KeyCode::Char('r') if recovery.conflict_notice.is_some() => match recovery.target {
                EditorTarget::Workflow { name, .. } => {
                    self.notice = Some(format!(
                        "Reloading latest revision for {name}.yaml (unsaved edits preserved)..."
                    ));
                    UpdateOutcome::handled(vec![Effect::GetWorkflow { name }])
                }
                EditorTarget::Config { scope } => {
                    let effect = self.fetch_effect_for_settings_scope(scope);
                    let req_id = self.config_state(scope).latest_req_id;
                    self.awaiting_conflict_reload = Some((scope, req_id));
                    self.notice = Some(format!(
                        "Reloading latest revision for {} config (unsaved edits preserved)...",
                        scope.as_str()
                    ));
                    UpdateOutcome::handled(vec![effect])
                }
            },
            KeyCode::Char('q') | KeyCode::Esc => {
                if let Some(target_label) = saving_label {
                    self.notice = Some(format!(
                        "Save in progress for {target_label}; wait for it to finish."
                    ));
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(r) = &mut self.editor_recovery {
                    r.confirm_discard = true;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(r) = &mut self.editor_recovery {
                    let max_scroll = r.estimated_max_scroll(self.viewport);
                    r.scroll = r.scroll.saturating_add(1).min(max_scroll);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(r) = &mut self.editor_recovery {
                    let max_scroll = r.estimated_max_scroll(self.viewport);
                    r.scroll = r.scroll.saturating_sub(1).min(max_scroll);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                let step = usize::from((self.viewport.1 / 2).max(4));
                if let Some(r) = &mut self.editor_recovery {
                    let max_scroll = r.estimated_max_scroll(self.viewport);
                    r.scroll = r.scroll.saturating_add(step).min(max_scroll);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                let step = usize::from((self.viewport.1 / 2).max(4));
                if let Some(r) = &mut self.editor_recovery {
                    let max_scroll = r.estimated_max_scroll(self.viewport);
                    r.scroll = r.scroll.saturating_sub(step).min(max_scroll);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Home | KeyCode::Char('g') => {
                if let Some(r) = &mut self.editor_recovery {
                    r.scroll = 0;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::End | KeyCode::Char('G') => {
                if let Some(r) = &mut self.editor_recovery {
                    r.scroll = r.estimated_max_scroll(self.viewport);
                }
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::ignored(),
        }
    }
}

/// Builds a rich deterministic [`TuiApp`] fixture for headless `TestBackend`
/// geometry, rendering, and navigation tests.
#[must_use]
pub fn seeded_app() -> TuiApp {
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::NodePath;
    use yunta_domain::meter::{Meter, Metered};
    use yunta_domain::spend::{Measure, SpendLimit, Usd, Used};
    use yunta_protocol::usage::UsageView;
    use yunta_protocol::views::{
        DecisionSummaryView, GraphEdgeView, GraphNodeView, NodeRouteView, RepeatVisits, RouteView,
        StepStanding, WorkflowInputKind, WorkflowInputView, WorkflowPlace,
    };

    let dec = yunta_render::stories::sample_plan_review_decision();
    let run_waiting_id = RunId::from_parts(1_700_000_000_001, 1);
    let run_running_id = RunId::from_parts(1_700_000_000_002, 2);
    let run_stopped_id = RunId::from_parts(1_700_000_000_003, 3);
    let mut dec_seeded = dec;
    dec_seeded.run = run_waiting_id.clone();

    let run_waiting = RunView {
        target: None,
        id: run_waiting_id.clone(),
        revision: 4,
        workflow: "fragua".into(),
        project: None,
        stopped_on: None,
        resumes_at: None,
        status: RunStatus::Waiting,
        stop_reason: None,
        limit_reached: None,
        outcome: None,
        request: Some("Cap retry backoff for HTTP 504".into()),
        base_sha: "abc1234".into(),
        head_commit: "def5678".into(),
        branch: Some("yunta/retry-backoff".into()),
        route: RouteView {
            stops: Vec::new(),
            nodes: vec![
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "agent".into(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Done,
                    visits: 1,
                    sign: None,
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("approve-plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "gate".into(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Waiting {
                        on: DecisionKind::Gate,
                    },
                    visits: 1,
                    sign: None,
                    parked_by: Some(dec_seeded.id.clone()),
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    seats: Vec::new(),
                    path: NodePath::parse("implement").unwrap_or_else(|_| NodePath::example()),
                    kind: "tasks".into(),
                    in_walk: true,
                    excluded_reason: None,
                    standing: StepStanding::Ahead,
                    visits: 0,
                    sign: None,
                    parked_by: None,
                },
            ],
        },
        tasks: Vec::new(),
        decisions: vec![DecisionSummaryView {
            can_resolve: None,
            id: dec_seeded.id.clone(),
            kind: DecisionKind::Gate,
            node: dec_seeded.node.clone(),
            open: true,
            pull_request_wait: None,
            about_the_checks: false,
            limit_reached: None,
            note_count: dec_seeded.notes.len(),
            resolved_option: None,
            expires_at: None,
        }],
        findings: dec_seeded.findings.clone(),
        sessions: Vec::new(),
        usage: UsageView {
            meter: Meter::read(Metered {
                spent: Used {
                    cost: Usd::from_micros(3_950_000),
                    tokens: 2_050_000,
                    unpriced_tokens: 0,
                },
                limit: SpendLimit::only(Measure::Cost, 25_000_000),
                ..Metered::default()
            }),
            ..UsageView::default()
        },
        repeat_visits: RepeatVisits::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    };

    let run_running = RunView {
        target: None,
        id: run_running_id.clone(),
        revision: 3,
        workflow: "bugfix-repro".into(),
        project: None,
        stopped_on: None,
        resumes_at: None,
        status: RunStatus::Running,
        stop_reason: None,
        limit_reached: None,
        outcome: None,
        request: Some("Investigate rotated signing key 401".into()),
        base_sha: "1112223".into(),
        head_commit: "4445556".into(),
        branch: Some("yunta/auth-rotation".into()),
        route: RouteView {
            stops: Vec::new(),
            nodes: vec![NodeRouteView {
                review_roles: Default::default(),
                seats: Vec::new(),
                path: NodePath::parse("reproduce").unwrap_or_else(|_| NodePath::example()),
                kind: "agent".into(),
                in_walk: true,
                excluded_reason: None,
                standing: StepStanding::Running,
                visits: 1,
                sign: None,
                parked_by: None,
            }],
        },
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView::default(),
        repeat_visits: RepeatVisits::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    };

    let run_stopped = RunView {
        target: None,
        id: run_stopped_id,
        revision: 2,
        workflow: "test-coverage".into(),
        project: None,
        stopped_on: None,
        resumes_at: None,
        status: RunStatus::Stopped,
        stop_reason: Some(yunta_domain::event::StopReason::Person),
        limit_reached: None,
        outcome: None,
        request: Some("Add ledger-core replay tests".into()),
        base_sha: "7778889".into(),
        head_commit: "7778889".into(),
        branch: Some("yunta/ledger-tests".into()),
        route: RouteView::default(),
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView::default(),
        repeat_visits: RepeatVisits::default(),
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        follows: None,
        worker_recovery: None,
        external_refs: Vec::new(),
    };

    let graph = WorkflowGraphView {
        workflow: "fragua".into(),
        nodes: vec![
            GraphNodeView {
                id: "plan".into(),
                kind: "agent".into(),
                standby: false,
                standing: Some(StepStanding::Done),
                sign: None,
            },
            GraphNodeView {
                id: "approve-plan".into(),
                kind: "gate".into(),
                standby: false,
                standing: Some(StepStanding::Waiting {
                    on: DecisionKind::Gate,
                }),
                sign: None,
            },
            GraphNodeView {
                id: "implement".into(),
                kind: "tasks".into(),
                standby: false,
                standing: Some(StepStanding::Ahead),
                sign: None,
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

    let mut app = TuiApp::with_initial_view(InitialView::Runs);
    app.bootstrapped = true;
    app.connected_role = Some(Role::Admin);
    app.connection.last_revision = 4;
    app.runs = vec![run_waiting.clone(), run_running, run_stopped];
    app.selected_run_id = Some(run_waiting_id.clone());
    app.workflows = vec![WorkflowSummaryView {
        inputs: vec![WorkflowInputView {
            name: "request".into(),
            kind: WorkflowInputKind::Text,
            required: true,
            default: None,
            description: None,
            values: Vec::new(),
            is_request: true,
        }],
        name: "fragua".into(),
        description: "Plan, implement, and verify changes".into(),
        place: WorkflowPlace::Project,
        node_count: 3,
        has_agents: true,
    }];
    let workflows = app.workflows.clone();
    // Nobody is on New run, so the list asks nothing.
    app.take_workflows(None, &workflows);
    app.run_graph_revisions.insert(run_waiting_id.clone(), 4);
    app.run_graphs.insert(run_waiting_id, graph);
    app
}

#[cfg(test)]
mod in_flight_graph_tests {
    use super::*;

    #[test]
    fn in_flight_run_graphs_clears_on_run_deleted_connection_changed_and_error() {
        let mut app = seeded_app();
        let rid = app.runs[0].id.clone();

        // 1. RunDeleted clears the deleted run's in-flight graph marker.
        app.in_flight_run_graphs.insert(rid.clone());
        let _ = app.apply_news(News::RunDeleted(rid.clone()));
        assert!(
            !app.in_flight_run_graphs.contains(&rid),
            "RunDeleted must remove the deleted run from in_flight_run_graphs"
        );

        // 2. ConnectionChanged clears all in-flight graph markers.
        app.in_flight_run_graphs.insert(rid.clone());
        let _ = app.apply_news(News::ConnectionChanged {
            connected: false,
            resyncing: true,
            detail: Some("reconnecting".into()),
        });
        assert!(
            app.in_flight_run_graphs.is_empty(),
            "ConnectionChanged must clear in_flight_run_graphs"
        );

        // 3. Error clears all in-flight graph markers so subsequent retries are not wedged.
        app.in_flight_run_graphs.insert(rid);
        let _ = app.apply_news(News::Error(yunta_protocol::error::ProtocolError::new(
            yunta_protocol::error::ErrorCode::Unavailable,
            Some("graph_fetch_failed"),
            "failed to fetch run graph",
        )));
        assert!(
            app.in_flight_run_graphs.is_empty(),
            "Error must clear in_flight_run_graphs"
        );
    }
}

#[cfg(test)]
mod settings_save_tests {
    use super::*;

    #[test]
    fn settings_serializes_saves_drops_obsolete_reloads_and_guards_409_recovery() {
        let mut app = TuiApp::new();
        app.connected_role = Some(Role::Admin);
        app.screen = ScreenId::Settings;
        app.settings_scope = SettingsScope::Project;
        let _ = app.fetch_effect_for_settings_scope(SettingsScope::Project);
        let init_req = app.project_config.latest_req_id;
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n".into(),
            revision: Some("rev-0".into()),
            req_id: init_req,
        });

        // Start a save -> concurrent inline edit (`i`) and duplicate save (`w`) are blocked while saving,
        // and unrelated `News::Error` must NOT unlock the in-flight save.
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        for ch in "# first".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let save1 = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert_eq!(save1.effects.len(), 1);
        assert!(app.project_config.saving);
        app.apply_news(News::Error(yunta_protocol::error::ProtocolError::new(
            yunta_protocol::error::ErrorCode::Unavailable,
            Some("unrelated_rpc"),
            "unrelated background failure",
        )));
        assert!(
            app.project_config.saving,
            "unrelated News::Error must not unlock an in-flight config save"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        assert!(
            !app.editing_settings,
            "inline editing must be blocked while a config save is in flight"
        );
        let dup_save = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert!(
            dup_save.effects.is_empty(),
            "overlapping save must be blocked while a save is in flight"
        );

        // Non-conflict config save failure (`EditorSaveFailed`) unlocks ONLY the failed scope.
        app.person_config.saving = true;
        app.apply_news(News::EditorSaveFailed {
            label: "project.config.yaml".into(),
            scope: Some(SettingsScope::Project),
            error: yunta_protocol::error::ProtocolError::new(
                yunta_protocol::error::ErrorCode::Unavailable,
                Some("io"),
                "transient write failure",
            ),
        });
        assert!(!app.project_config.saving);
        assert!(
            app.person_config.saving,
            "Project save failure must not unlock an unrelated Person save"
        );
        app.person_config.saving = false;

        // Retry save -> completes and allocates post-save reload req_id.
        let save1_retry = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert_eq!(save1_retry.effects.len(), 1);
        let post_save_effects = app.apply_news(News::ConfigSaved {
            scope: SettingsScope::Project,
            saved_source: "version: 1\n# first\n".into(),
        });
        assert!(!app.project_config.saving);
        assert!(!app.project_config.dirty);
        let post_save_req = match post_save_effects.first() {
            Some(Effect::GetConfig { req_id, .. }) => *req_id,
            other => panic!("expected post-save GetConfig effect, got {other:?}"),
        };
        assert!(post_save_req > init_req);

        // Delayed pre-save reload arriving while clean must be dropped without reverting source/revision.
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n".into(),
            revision: Some("rev-0".into()),
            req_id: init_req,
        });
        assert!(app.project_config.source.contains("# first"));

        // Operator starts `# second` BEFORE reload arrives, AND a reconnect supersedes with a newer req_id.
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        for ch in "# second".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(app.project_config.dirty);
        let reconnect_eff = app.fetch_effect_for_settings_scope(SettingsScope::Project);
        let reconnect_req = match reconnect_eff {
            Effect::GetConfig { req_id, .. } => req_id,
            other => panic!("expected reconnect GetConfig, got {other:?}"),
        };
        assert!(reconnect_req > post_save_req);

        // Superseded post-save reload is dropped; newer reconnect reload with matching source advances CAS!
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# first\n".into(),
            revision: Some("rev-1".into()),
            req_id: post_save_req,
        });
        assert_eq!(app.project_config.revision.as_deref(), Some("rev-0"));
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# first\n".into(),
            revision: Some("rev-1".into()),
            req_id: reconnect_req,
        });
        assert_eq!(app.project_config.revision.as_deref(), Some("rev-1"));
        assert!(app.project_config.source.contains("# second"));
        assert!(app.project_config.dirty);

        // Pressing `w` submits `# second` with updated `rev-1`; simulate external-editor save & recovery guard.
        let save2 = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert_eq!(
            save2.effects,
            vec![Effect::CheckConfig {
                scope: SettingsScope::Project,
                source: "version: 1\n# first\n# second\n".into(),
                expected_revision: Some("rev-1".into()),
            }]
        );

        // Enter 409 Conflict recovery; arm `r`, verify stale response does NOT clear conflict, then matching clears it.
        app.apply_news(News::ConfigSaveConflict {
            scope: SettingsScope::Project,
            message: "stale revision".into(),
        });
        assert!(!app.project_config.saving);
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        app.apply_news(News::ConfigSaved {
            scope: SettingsScope::Person,
            saved_source: "version: 1\n# person\n".into(),
        });
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        let reload_step = app.handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
        let conflict_req = match reload_step.effects.first() {
            Some(Effect::GetConfig { req_id, .. }) => *req_id,
            other => panic!("expected conflict reload GetConfig, got {other:?}"),
        };
        // Stale response arriving after `r` was armed must NOT clear conflict.
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# remote\n".into(),
            revision: Some("rev-2".into()),
            req_id: reconnect_req,
        });
        assert!(app
            .editor_recovery
            .as_ref()
            .unwrap()
            .conflict_notice
            .is_some());
        // Matching conflict reload refreshes expected_revision and enables saving.
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# remote\n".into(),
            revision: Some("rev-2".into()),
            req_id: conflict_req,
        });
        let rec = app.editor_recovery.as_ref().unwrap();
        assert!(rec.conflict_notice.is_none());
        assert!(rec.ready_to_save);
        assert_eq!(rec.expected_revision.as_deref(), Some("rev-2"));

        // Saving from EditorDiagnostics sets `saving = true` and blocks `e`/`q`/`Esc`/duplicate `w`/discard `Enter` while in flight.
        let save_from_rec = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert_eq!(save_from_rec.effects.len(), 1);
        assert!(app.project_config.saving);
        let dup_rec_save = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert!(
            dup_rec_save.effects.is_empty(),
            "EditorDiagnostics must block duplicate `w` while a config save is in flight"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        assert!(
            app.pending_editor.is_none(),
            "EditorDiagnostics must block `e` while a config save is in flight"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('q')), false);
        assert!(
            !app.editor_recovery.as_ref().unwrap().confirm_discard,
            "EditorDiagnostics must block `q` discard while a config save is in flight"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(
            !app.editor_recovery.as_ref().unwrap().confirm_discard,
            "EditorDiagnostics must block `Esc` discard while a config save is in flight"
        );
        // Even if discard confirmation was already open, `Enter` must refuse while saving.
        app.editor_recovery.as_mut().unwrap().confirm_discard = true;
        let discard_enter = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(discard_enter.effects.is_empty());
        assert!(
            app.editor_recovery.is_some(),
            "EditorDiagnostics discard Enter must not drop recovery while a config save is in flight"
        );
        app.editor_recovery.as_mut().unwrap().confirm_discard = false;

        // Save completes cleanly, then cancelling Settings `r` discard must NOT invalidate the pending post-save reload.
        let post_rec_effects = app.apply_news(News::ConfigSaved {
            scope: SettingsScope::Project,
            saved_source: "version: 1\n# first\n# second\n".into(),
        });
        assert!(!app.project_config.saving);
        assert_eq!(app.screen, ScreenId::Settings);
        let post_rec_req = match post_rec_effects.first() {
            Some(Effect::GetConfig { req_id, .. }) => *req_id,
            other => panic!("expected post-recovery GetConfig, got {other:?}"),
        };
        // Clean stale response (old conflict_req) must not revert clean source.
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# remote\n".into(),
            revision: Some("rev-2".into()),
            req_id: conflict_req,
        });
        assert!(app.project_config.source.contains("# second"));
        // Operator starts `# third`, presses `r` (opens discard modal), then cancels with `Esc`.
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        for ch in "# third".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let open_discard = app.handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
        assert!(open_discard.effects.is_empty());
        assert!(app.lifecycle_confirm.is_some());
        let cancel_discard = app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(cancel_discard.effects.is_empty());
        assert!(app.lifecycle_confirm.is_none());
        // The pending post-save reload for `# first\n# second\n` must still be accepted and advance CAS to `rev-3`.
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# first\n# second\n".into(),
            revision: Some("rev-3".into()),
            req_id: post_rec_req,
        });
        assert_eq!(
            app.project_config.revision.as_deref(),
            Some("rev-3"),
            "cancelling Settings discard confirmation must not invalidate an outstanding post-save reload"
        );
        // Different remote source from another writer must not advance a dirty draft's CAS revision.
        app.project_config.save_reload_req_id = Some(post_rec_req);
        app.project_config.last_saved_source = Some("version: 1\n# first\n# second\n".into());
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n# external-writer\n".into(),
            revision: Some("rev-4".into()),
            req_id: post_rec_req,
        });
        assert_ne!(
            app.project_config.revision.as_deref(),
            Some("rev-4"),
            "different remote source from another writer must not advance dirty draft CAS revision"
        );

        // Cross-scope serialization: while Person is saving, Project cannot start `w` or `e`.
        app.person_config.saving = true;
        app.settings_scope = SettingsScope::Project;
        let cross_w = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert!(
            cross_w.effects.is_empty(),
            "Settings must serialize saves across scopes while another scope is saving"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        assert!(
            app.pending_editor.is_none(),
            "Settings must not launch external editor while another scope save is in flight"
        );
        app.person_config.saving = false;

        // An unrelated Project save failure must not mutate Person's conflict recovery buffer or enable `w`.
        app.project_config.saving = true;
        app.apply_news(News::ConfigSaveConflict {
            scope: SettingsScope::Person,
            message: "person stale".into(),
        });
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        assert!(!app.editor_recovery.as_ref().unwrap().ready_to_save);
        app.apply_news(News::EditorSaveFailed {
            label: "project.config.yaml".into(),
            scope: Some(SettingsScope::Project),
            error: yunta_protocol::error::ProtocolError::new(
                yunta_protocol::error::ErrorCode::Unavailable,
                Some("timeout"),
                "project write timed out",
            ),
        });
        assert!(!app.project_config.saving);
        let person_rec = app.editor_recovery.as_ref().unwrap();
        assert!(
            person_rec.editor_error.is_none(),
            "Project EditorSaveFailed must not overwrite Person recovery editor_error"
        );
        assert!(
            !person_rec.ready_to_save,
            "Project EditorSaveFailed must not enable `w` on Person conflict recovery"
        );
        assert!(person_rec.conflict_notice.is_some());

        // Command palette must not open or navigate away while EditorDiagnostics owns an active recovery buffer.
        let palette_attempt = app.handle_key(KeyEvent::plain(KeyCode::Char(':')), false);
        assert!(palette_attempt.effects.is_empty());
        assert!(
            !app.palette.open,
            "EditorDiagnostics must block opening the command palette so recovery drafts cannot be stranded"
        );
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);

        // A run that moves or starts while the recovery is on display must not take its place.
        let run = seeded_app().runs[0].clone();
        let started = News::RunStarted {
            screen: crate::intent::NewRunId::Project(None),
            run: run.clone(),
            warnings: Vec::new(),
        };
        for news in [News::RunUpdated(run), started] {
            let _ = app.apply_news(news);
            assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        }

        // Even if a same-scope EditorSaveFailed sets `editor_error` during conflict recovery,
        // `w` in EditorDiagnostics must remain blocked until `r` refreshes revision, and cross-scope
        // conflicts must not overwrite the active recovery buffer.
        app.apply_news(News::EditorSaveFailed {
            label: "person.config.yaml".into(),
            scope: Some(SettingsScope::Person),
            error: yunta_protocol::error::ProtocolError::new(
                yunta_protocol::error::ErrorCode::Unavailable,
                Some("timeout"),
                "person transient failure",
            ),
        });
        assert!(app.editor_recovery.as_ref().unwrap().editor_error.is_some());
        let retry_during_conflict = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert!(
            retry_during_conflict.effects.is_empty(),
            "EditorDiagnostics `w` must stay blocked while conflict_notice is present even if editor_error is set"
        );
        let conflict_other_scope = app.apply_news(News::ConfigSaveConflict {
            scope: SettingsScope::Project,
            message: "project stale".into(),
        });
        assert!(conflict_other_scope.is_empty());
        assert_eq!(
            app.editor_recovery.as_ref().map(|r| &r.target),
            Some(&EditorTarget::Config {
                scope: SettingsScope::Person
            }),
            "cross-scope conflict must not overwrite an existing recovery buffer"
        );

        // Discard Person recovery cleanly and verify workflow save serialization in EditorDiagnostics.
        app.handle_key(KeyEvent::plain(KeyCode::Char('q')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(app.editor_recovery.is_none());

        let wf_effects = app.apply_editor_outcome(EditorOutcome::Edited {
            target: EditorTarget::Workflow {
                name: "ship".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
            },
            label: "ship.yaml".into(),
            source: "version: 1\ndescription: ship\nnodes:\n  s:\n    kind: command\n    script: echo ok\n".into(),
            expected_revision: Some("wf-rev-1".into()),
            local_diagnostics: Vec::new(),
        });
        assert_eq!(wf_effects.len(), 1);
        assert_eq!(app.saving_workflow.as_deref(), Some("ship"));
        app.screen = ScreenId::EditorDiagnostics;
        app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        assert!(
            app.pending_editor.is_none(),
            "EditorDiagnostics must block `e` while a workflow save is in flight"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('q')), false);
        assert!(
            !app.editor_recovery.as_ref().unwrap().confirm_discard,
            "EditorDiagnostics must block discard while a workflow save is in flight"
        );
        app.apply_news(News::WorkflowSaved(
            yunta_protocol::methods::WorkflowSaveResult {
                name: "ship".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                revision: "wf-rev-2".into(),
            },
        ));
        assert!(app.saving_workflow.is_none());
        assert!(app.editor_recovery.is_none());
    }
}
