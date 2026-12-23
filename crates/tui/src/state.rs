//! Pure, deterministic TUI state machine (`TuiApp`) testable headlessly
//! against [`ratatui::backend::TestBackend`] at 60x24, 80x24, and 120x35.
//!
//! Reads only `yunta-protocol` views and emits protocol-only [`Effect`] values.
//! Never references internal engine run-state types or folds raw events.

mod execution;
pub(crate) mod settings;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use surco_tty::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseKind};
use yunta_domain::document::Receipt;
use yunta_domain::event::{Event, RunStatus};
use yunta_domain::id::{DecisionId, GateId, OptionId, RunId, RunnerName};
use yunta_domain::initiative::InitiativeView;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    MergeQueueStatusView, Method, ProviderProbeResult, Role, RunPruneResult, RunRequest,
};
use yunta_protocol::views::{
    DaemonStatusView, MigrationDomain, MigrationSeverity, PackSummary, PendingMigrationView,
    PreflightIssue, PreflightIssueKind, PreflightReport, ProjectInitView, ProviderModelCatalogView,
    ProviderStatusView, RemediationAction, RunView, VoiceMessage, WorkflowGraphView,
    WorkflowInputKind, WorkflowInputView, WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::plan::{applied_lines, format_plan_review_message, PlanReviewMessage};
use yunta_render::views::ordered_runs;

/// Maximum automatic follow-up `decision.get` retries when replies arrive with `revision: None`,
/// preventing infinite retry loops while keeping confirmation fail-closed.
const MAX_UNVERIFIED_DECISION_RETRIES: u8 = 2;

use crate::editor::{
    enrich_config_daemon_diagnostics, enrich_workflow_daemon_diagnostics, EditorOutcome,
    EditorRequest, EditorTarget,
};
use crate::intent::{fuzzy_rank, fuzzy_rank_fields, Effect, News, SettingsScope, TextEditBuffer};
use crate::plan_review_state::{PlanPlaceKind, PlanReviewState, MIN_FULL_COLS, MIN_FULL_ROWS};
pub use crate::secondary_state::{
    EditorRecoveryState, HealthMetricRow, HealthState, KnowledgeState, KnowledgeTab,
    MigrationConfirmState, MigrationsState, PaletteAction, PaletteItem, PaletteState,
};

/// Keep the latest 200 raw frames for replay detection and bounded display work.
pub const MAX_VOICE_LINES: usize = 200;

/// The weighted tokens `g` / `Space g` add to a run's budget: a fixed step that lets a stopped run
/// go on without a decision, and that a person raises again with another press.
const QUICK_TOKEN_GRANT: u64 = 500_000;

/// The values a choice input offers, side by side: `true` and `false` for a `bool`, the declared
/// values for an `enum`, none for an input that takes text.
fn choice_values(input: &WorkflowInputView) -> Vec<String> {
    match input.kind {
        WorkflowInputKind::Bool => vec!["true".to_string(), "false".to_string()],
        WorkflowInputKind::Enum => input.values.clone(),
        WorkflowInputKind::Text | WorkflowInputKind::Int | WorkflowInputKind::Document { .. } => {
            Vec::new()
        }
    }
}

/// The quick grant `g` / `Space g` sends for `run`, in the notation the engine reads.
fn quick_grant(run_id: RunId) -> Effect {
    Effect::GrantRun {
        run_id,
        cap: yunta_domain::event::CapKind::Tokens,
        amount: yunta_domain::event::CapKind::Tokens
            .notation()
            .write(QUICK_TOKEN_GRANT),
    }
}

/// What the quick grant raises, in the words the engine answers it with, for its key hints.
#[must_use]
pub fn quick_grant_hint() -> String {
    yunta_domain::grant::offer(
        yunta_domain::event::CapKind::Tokens,
        QUICK_TOKEN_GRANT,
        None,
    )
}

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
    /// Open directly on the Run Detail / Map view (`yunta status <run>`).
    Run(RunId),
    /// Open directly on the waiting Plan Review Desk (`yunta decide <run>`).
    Decide(RunId),
}

/// Top-level screen in the native Ratatui TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenId {
    Inbox,
    Runs,
    StartForm,
    RunMap,
    LiveSession,
    PlanReview,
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

/// What the engine did to one run or refused for it. It shows under that run's header while
/// one of its screens is on display, never under another run, and goes when the person leaves
/// them. Not `notice`: a notice is about no run and keeps its place in the cockpit header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunMessage {
    pub run: RunId,
    pub words: RunWords,
}

/// The words of a [`RunMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunWords {
    /// Lines the engine or the screen said, each on its own row.
    Said(Vec<String>),
    /// The engine's refusal.
    Refused(ProtocolError),
}

impl RunWords {
    fn said(line: impl Into<String>) -> Self {
        Self::Said(vec![line.into()])
    }
}

/// Pending 2-step confirmation for a run or setup action.
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleConfirm {
    pub title: String,
    pub consequence: String,
    pub effect: Effect,
}

/// Focused field inside [`StartFormState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartField {
    Workflow,
    Request,
    Gate(usize),
    Input(String),
}

/// One move a person makes on a choice input (a `bool`, or an `enum` with values), whose
/// values sit side by side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceMove {
    /// The value left of the chosen one; with none chosen, the first.
    Left,
    /// The value right of the chosen one; with none chosen, the last.
    Right,
    /// The next value, from the last back to the first; with none chosen, the first.
    Next,
}

/// State of the interactive Start Run form.
///
/// The form holds the request text, one text across workflows, and per workflow the text of
/// each input the person set to something other than its default, as
/// [`WorkflowInputView::held`] decides when the person leaves the field. A field that holds
/// nothing shows its default, which the engine applies as the workflow wrote it. The engine is
/// the only judge of a value: the form sends what it holds ([`StartFormState::request_for`]) and
/// paints the report that comes back, at the field each input issue names.
///
/// While a `run.start` is in flight ([`StartFormState::starting`]) the form holds still: it
/// takes no key but the one that leaves it, keeps its workflow when the list is read again, and
/// sends no check, so the refusal that lands answers for what the form holds. The start asks for
/// the answer as soon as the run exists, so the hold ends once the run is written or refused, and
/// the run opens while it runs.
#[derive(Debug, Clone, Default)]
pub struct StartFormState {
    /// The workflow the form is on, by name, so a list read again in another order keeps it;
    /// `None` until a person or a list picks one, and the form is then on the first listed.
    pub selected_workflow: Option<String>,
    pub workflow_detail: Option<WorkflowSourceView>,
    pub focus: Option<StartField>,
    /// The text of the focused field while the person types into it, kept apart from what the
    /// form holds until the person leaves the field.
    pub editing: Option<TextEditBuffer>,
    pub request: String,
    pub selected_gates: BTreeMap<String, Option<String>>,
    /// Overrides for this form and workflow only, keyed by exact step path.
    pub runners: BTreeMap<String, RunnerName>,
    pub(crate) runner_picker: Option<execution::RunnerPicker>,
    /// Esc from a setup screen resumes the same checked launch instead of opening a new one.
    pub(crate) return_from_setup: bool,
    /// The text of each input the person set, by workflow and then by input: only texts
    /// [`WorkflowInputView::held`] gave.
    pub inputs: BTreeMap<String, BTreeMap<String, String>>,
    pub scroll: usize,
    pub follow_focus: bool,
    /// The form's last report: a preflight's, or the one a refused start carried.
    pub preflight: Option<PreflightReport>,
    pub preflight_seq: u64,
    pub preflight_loading: bool,
    pub preflight_error: Option<ProtocolError>,
    /// What the last `run.preflight` carried, which [`Self::preflight`] answers.
    pub asked: Option<RunRequest>,
    /// The workflow of the `run.start` in flight, which holds the form still until its answer
    /// lands.
    pub starting: Option<String>,
    pub start_error: Option<ProtocolError>,
    pub show_init_yaml: bool,
}

impl StartFormState {
    /// Returns the currently focused field (defaulting to `Workflow`).
    #[must_use]
    pub fn active_field(&self) -> StartField {
        self.focus.clone().unwrap_or(StartField::Workflow)
    }

    #[must_use]
    pub const fn typing(&self) -> bool {
        self.editing.is_some()
    }

    /// The inputs `workflow` declares, as its last report or `workflow.get` gave them.
    #[must_use]
    pub fn declared_inputs(&self, workflow: &str) -> &[WorkflowInputView] {
        let reported = self
            .preflight
            .as_ref()
            .filter(|report| report.workflow == workflow && !report.inputs.is_empty())
            .map(|report| report.inputs.as_slice());
        let fetched = self
            .workflow_detail
            .as_ref()
            .filter(|detail| detail.name == workflow)
            .map(|detail| detail.inputs.as_slice());
        reported.or(fetched).unwrap_or(&[])
    }

    /// Returns `true` when a request-bound input still needs a value from the person.
    #[must_use]
    pub fn is_request_required(&self, workflow: &str) -> bool {
        self.declared_inputs(workflow)
            .iter()
            .any(|inp| inp.is_request && inp.needs_value())
    }

    /// Returns the first non-empty description declared on a request-bound input.
    #[must_use]
    pub fn request_description(&self, workflow: &str) -> Option<&str> {
        self.declared_inputs(workflow)
            .iter()
            .filter(|inp| inp.is_request)
            .filter_map(|inp| inp.description.as_deref().map(str::trim))
            .find(|desc| !desc.is_empty())
    }

    /// The inputs of `workflow` the form shows as fields: every declared input the request text
    /// does not fill.
    #[must_use]
    pub fn custom_inputs(&self, workflow: &str) -> Vec<&WorkflowInputView> {
        self.declared_inputs(workflow)
            .iter()
            .filter(|inp| !inp.is_request)
            .collect()
    }

    /// Returns gate names in deterministic sorted order.
    #[must_use]
    pub fn gate_names(&self) -> Vec<String> {
        self.workflow_detail
            .as_ref()
            .map(|wf| wf.gates.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// The text the person set for `input` of `workflow`.
    #[must_use]
    pub fn held(&self, workflow: &str, input: &str) -> Option<&str> {
        self.inputs
            .get(workflow)
            .and_then(|held| held.get(input))
            .map(String::as_str)
    }

    /// The text `input` shows: the person's, else the workflow's default.
    #[must_use]
    pub fn shown<'a>(&'a self, workflow: &str, input: &'a WorkflowInputView) -> Option<&'a str> {
        self.held(workflow, &input.name)
            .or(input.default.as_deref())
    }

    /// Leaves `input` of `workflow` as `text`: holds what [`WorkflowInputView::held`] makes of
    /// it, and nothing when that is no text.
    fn hold(&mut self, workflow: &str, input: &WorkflowInputView, text: &str) {
        match input.held(text) {
            Some(held) => {
                self.inputs
                    .entry(workflow.to_string())
                    .or_default()
                    .insert(input.name.clone(), held.to_string());
            }
            None => {
                if let Some(inputs) = self.inputs.get_mut(workflow) {
                    inputs.remove(&input.name);
                    if inputs.is_empty() {
                        self.inputs.remove(workflow);
                    }
                }
            }
        }
    }

    /// What the form sends for `workflow`, the same in `run.preflight` and `run.start`: the
    /// request text unless it is empty, each input the form holds, and the gate answers. An
    /// untouched default is never in it.
    #[must_use]
    pub fn request_for(&self, workflow: &str) -> RunRequest {
        RunRequest {
            workflow: workflow.to_string(),
            request: Some(self.request.clone()).filter(|request| !request.is_empty()),
            inputs: self.inputs.get(workflow).cloned().unwrap_or_default(),
            runners: if self
                .selected_workflow
                .as_deref()
                .is_none_or(|name| name == workflow)
            {
                self.runners.clone()
            } else {
                BTreeMap::new()
            },
            gates: self
                .selected_gates
                .iter()
                .filter_map(|(gate, option)| {
                    Some((
                        GateId::parse(gate).ok()?,
                        OptionId::parse(option.as_deref()?).ok()?,
                    ))
                })
                .collect(),
            ..RunRequest::default()
        }
    }

    /// The report while no `run.preflight` is in flight: the one the form paints.
    #[must_use]
    pub fn settled_report(&self) -> Option<&PreflightReport> {
        self.preflight.as_ref().filter(|_| !self.preflight_loading)
    }

    /// The field `issue` names, when it is an input issue for a field of the form: the request
    /// text for a request-bound input.
    #[must_use]
    pub fn issue_field(&self, workflow: &str, issue: &PreflightIssue) -> Option<StartField> {
        let (PreflightIssueKind::InputMissing { input }
        | PreflightIssueKind::InputInvalid { input, .. }) = &issue.kind
        else {
            return None;
        };
        let declared = self
            .declared_inputs(workflow)
            .iter()
            .find(|inp| &inp.name == input);
        match declared {
            Some(inp) if inp.is_request => Some(StartField::Request),
            Some(_) => Some(StartField::Input(input.clone())),
            None => (input == "request").then_some(StartField::Request),
        }
    }

    /// The first issue of the painted report that names `field`.
    #[must_use]
    pub fn field_issue(&self, workflow: &str, field: &StartField) -> Option<&PreflightIssue> {
        self.settled_report()?
            .issues
            .iter()
            .find(|issue| self.issue_field(workflow, issue).as_ref() == Some(field))
    }

    /// The first field an issue of the painted report names.
    #[must_use]
    pub fn first_issue_field(&self, workflow: &str) -> Option<StartField> {
        self.settled_report()?
            .issues
            .iter()
            .find_map(|issue| self.issue_field(workflow, issue))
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

/// Operations that require the local terminal host.
#[derive(Debug, Clone, Copy)]
pub enum Foreground {
    Suspend,
    EditNote,
    StartPractice,
}

/// Where the probe of one provider stands on the Providers screen.
///
/// Not the provider's status: the status lists what stops a launch; the probe also proves each step.
#[derive(Debug, Clone)]
pub enum ProviderProbe {
    Running,
    Answered(Box<ProviderProbeResult>),
    Failed(String),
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

#[derive(Debug, Clone)]
struct Correction {
    source: RunId,
    workflow: String,
    project: Option<String>,
    workspace: Option<String>,
    previous_form: StartFormState,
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
    pub run_detail_tab: RunDetailTab,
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

    pub workflows: Vec<WorkflowSummaryView>,
    pub workflow_graphs: BTreeMap<String, WorkflowGraphView>,
    pub run_graphs: BTreeMap<RunId, WorkflowGraphView>,
    pub run_graph_revisions: BTreeMap<RunId, u64>,
    pub in_flight_run_graphs: BTreeSet<RunId>,
    pub start_form: StartFormState,
    correction: Option<Correction>,

    pub active_run: Option<RunView>,
    pub active_receipt: Option<(RunId, Receipt)>,
    pub active_events: Option<(RunId, Vec<Event>)>,
    pub pending_open_run: Option<RunId>,
    pub pending_open_decision_run: Option<RunId>,
    pub pending_open_decision: Option<DecisionId>,
    pub selected_node: usize,
    pub dag_scroll: usize,
    pub receipt_scroll: usize,
    pub events_scroll: usize,
    pub runner_override: Option<String>,

    pub voice: VecDeque<VoiceMessage>,
    pub voice_scroll: usize,
    pub voice_tailing: bool,
    pub voice_tools_open: bool,
    pub voice_unread_below: usize,
    pub steer_input: TextEditBuffer,
    steer_visit: Option<(RunId, yunta_domain::id::SessionId, u32)>,
    steer_drafts: BTreeMap<(RunId, yunta_domain::id::SessionId, u32), TextEditBuffer>,
    pub steering: bool,

    pub plan_review: Option<PlanReviewState>,
    draft_reviews: BTreeMap<DecisionId, PlanReviewState>,
    /// App-wide monotonic counter for submitted note IDs so recreating `PlanReviewState`
    /// never resets `submission_id` back to 1 and collides with late in-flight replies.
    pub next_note_submission_id: u64,
    /// Bounded automatic retry count for `DecisionLoaded`/`NoteSaved` replies lacking verified revision.
    decision_rev_retry_count: u8,
    /// Decision currently tracking `decision_rev_retry_count` so opening a different decision resets retries.
    decision_rev_retry_target: Option<DecisionId>,
    pub daemon_status: Option<DaemonStatusView>,
    pub connected_role: Option<Role>,
    pub init_preview: Option<ProjectInitView>,
    pub init_preview_loading: bool,
    pub init_applying: bool,
    pub providers: Vec<ProviderStatusView>,
    pub provider_models: Vec<ProviderModelCatalogView>,
    pub provider_models_loaded: bool,
    pub provider_models_error: Option<String>,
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
    detail_origin: ScreenId,
    review_origin: ScreenId,
    session_origin: ScreenId,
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
    pub person_config: ScopeConfigState,
    pub project_config: ScopeConfigState,
    pub org_config: ScopeConfigState,
    pub settings_edit_line: TextEditBuffer,
    pub editing_settings: bool,
    pub(crate) editing_field: Option<settings::Edit>,
    pub settings_scroll: usize,

    pub lifecycle_confirm: Option<LifecycleConfirm>,
    pub last_prune_preview: Option<RunPruneResult>,
    pub notice: Option<String>,
    pub last_error: Option<ProtocolError>,
    pub run_message: Option<RunMessage>,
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
        let (screen, pending_open_run, pending_open_decision_run) = match &initial {
            InitialView::Inbox => (ScreenId::Inbox, None, None),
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
            workflows: Vec::new(),
            workflow_graphs: BTreeMap::new(),
            run_graphs: BTreeMap::new(),
            run_graph_revisions: BTreeMap::new(),
            in_flight_run_graphs: BTreeSet::new(),
            start_form: StartFormState::default(),
            correction: None,
            active_run: None,
            active_receipt: None,
            active_events: None,
            pending_open_run,
            pending_open_decision_run,
            pending_open_decision: None,
            selected_node: 0,
            dag_scroll: 0,
            receipt_scroll: 0,
            events_scroll: 0,
            runner_override: None,
            voice: VecDeque::new(),
            voice_scroll: 0,
            voice_tailing: true,
            voice_tools_open: false,
            voice_unread_below: 0,
            steer_input: TextEditBuffer::new(),
            steer_visit: None,
            steer_drafts: BTreeMap::new(),
            steering: false,
            plan_review: None,
            draft_reviews: BTreeMap::new(),
            next_note_submission_id: 0,
            decision_rev_retry_count: 0,
            decision_rev_retry_target: None,
            daemon_status: None,
            connected_role: None,
            init_preview: None,
            init_preview_loading: false,
            init_applying: false,
            providers: Vec::new(),
            provider_models: Vec::new(),
            provider_models_loaded: false,
            provider_models_error: None,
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
            review_origin: ScreenId::RunMap,
            session_origin: ScreenId::RunMap,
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
            person_config: ScopeConfigState::default(),
            project_config: ScopeConfigState::default(),
            org_config: ScopeConfigState::default(),
            settings_edit_line: TextEditBuffer::new(),
            editing_settings: false,
            editing_field: None,
            settings_scroll: 0,
            lifecycle_confirm: None,
            last_prune_preview: None,
            notice: None,
            last_error: None,
            run_message: None,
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
            Effect::ListWorkflows,
            Effect::GetProviderStatus,
            Effect::GetProviderModels,
            Effect::GetMergeQueueStatus,
            Effect::ListInitiatives,
        ];
        match &self.initial_view {
            InitialView::Inbox | InitialView::Runs => {}
            InitialView::Run(id) | InitialView::Decide(id) => {
                effects.push(Effect::GetRun { run_id: id.clone() });
            }
        }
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
        for c in &self.provider_models {
            if !ids.contains(&c.provider) {
                ids.push(c.provider.clone());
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

    /// Returns deduplicated typed remediations active on `StartForm`, derived strictly
    /// from structured `PreflightIssue` entries and raced `run.start` error rules.
    #[must_use]
    pub fn start_form_remediations(&self) -> Vec<RemediationAction> {
        let mut actions: Vec<RemediationAction> = Vec::new();
        let mut push_unique = |action: RemediationAction| {
            if !actions.contains(&action) {
                actions.push(action);
            }
        };
        if !self.start_form.preflight_loading && !self.is_in_maintenance() {
            if let Some(report) = &self.start_form.preflight {
                if !report.ok() {
                    for issue in &report.issues {
                        if let Some(rem) = &issue.remediation {
                            match rem {
                                RemediationAction::InspectWorkflow { workflow }
                                    if workflow.is_empty() => {}
                                RemediationAction::EditConfig { scope }
                                    if Self::editable_settings_scope(scope).is_none() => {}
                                _ => push_unique(rem.clone()),
                            }
                        } else {
                            match &issue.kind {
                                PreflightIssueKind::ProjectNotInitialized => {
                                    push_unique(RemediationAction::InitProject);
                                }
                                PreflightIssueKind::Provider { .. }
                                | PreflightIssueKind::GatewayUnavailable { .. } => {
                                    push_unique(RemediationAction::CheckProviders);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        for err in [
            self.start_form.preflight_error.as_ref(),
            self.start_form.start_error.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            match err.rule.as_deref() {
                Some("project_not_initialized") => push_unique(RemediationAction::InitProject),
                Some("config_invalid") => push_unique(RemediationAction::EditConfig {
                    scope: "project".to_string(),
                }),
                Some("migration_required") => push_unique(RemediationAction::RunMigrate),
                _ => {}
            }
        }
        if self.is_in_maintenance() {
            push_unique(RemediationAction::RunMigrate);
        }
        actions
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
                        SettingsScope::Organization => false,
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
        self.migrations.on_resize(cols, rows);
    }

    /// Updates terminal focus state (used to guard `PlanReview` confirmation commits). Coming
    /// back to an open decision reads it again, because a person who left to edit the
    /// configuration changed what it offers and no event says so.
    pub fn on_focus(&mut self, focused: bool) -> Vec<Effect> {
        self.terminal_focused = focused;
        self.focus_explicitly_lost = !focused;
        let live = self.is_live();
        match &mut self.plan_review {
            Some(pr) if focused && self.screen == ScreenId::PlanReview && pr.decision.open => {
                pr.ask_read(live).into_iter().collect()
            }
            Some(_) | None => Vec::new(),
        }
    }

    /// Whether the stream is live: connected and not resyncing.
    fn is_live(&self) -> bool {
        self.connection.connected && !self.connection.resyncing
    }

    /// Whether one of `run`'s screens is on display: its run map, its live session, or a
    /// decision of it.
    fn shows_run(&self, run: &RunId) -> bool {
        matches!(
            self.screen,
            ScreenId::RunMap | ScreenId::LiveSession | ScreenId::PlanReview
        ) && self
            .active_run
            .as_ref()
            .is_some_and(|active| &active.id == run)
    }

    /// Says `words` about `run` where the person is: under the run's header while one of its
    /// screens is on display, else on the cockpit's message line. Never under another run.
    fn say_about_run(&mut self, run: &RunId, words: RunWords) {
        if self.shows_run(run) {
            self.run_message = Some(RunMessage {
                run: run.clone(),
                words,
            });
            return;
        }
        match words {
            RunWords::Said(lines) => self.notice = Some(lines.join("; ")),
            RunWords::Refused(error) => self.last_error = Some(error),
        }
    }

    /// A message about a run goes once the person left that run's screens.
    fn forget_run_message_left_behind(&mut self) {
        if self
            .run_message
            .as_ref()
            .is_some_and(|message| !self.shows_run(&message.run))
        {
            self.run_message = None;
        }
    }

    /// Prepares app state for POSIX shell suspension (`Ctrl+Z`): clears pending
    /// chords and disarms any armed confirmation while retaining drafts & selection.
    pub fn on_suspend(&mut self) {
        self.space_chord = false;
        self.pending_g_prefix = false;
        self.lifecycle_confirm = None;
        self.migrations.disarm_confirm();
        if let Some(pr) = &mut self.plan_review {
            pr.disarm_confirm(Some(format_plan_review_message(
                PlanReviewMessage::SuspendedDisarmed,
            )));
        }
    }

    /// Handles bracketed paste events strictly inside active text modes.
    pub fn handle_paste(&mut self, raw: &str) -> UpdateOutcome {
        if self.palette.open {
            self.palette.query.insert_paste(raw);
            self.palette.selected = 0;
            return UpdateOutcome::handled(Vec::new());
        }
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
        if self.screen == ScreenId::StartForm {
            if let Some(text) = &mut self.start_form.editing {
                text.insert_paste(raw);
                return UpdateOutcome::handled(Vec::new());
            }
        }
        if self.steering {
            self.steer_input.insert_paste(raw);
            return UpdateOutcome::handled(Vec::new());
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
        if self.screen == ScreenId::PlanReview {
            if let Some(pr) = &mut self.plan_review {
                if pr.note_draft.is_some() {
                    // Never mutate the active note anchor target on mouse wheel scroll.
                    match mouse.kind {
                        MouseKind::ScrollUp => {
                            pr.scroll = pr.scroll.saturating_sub(1);
                            return UpdateOutcome::handled(Vec::new());
                        }
                        MouseKind::ScrollDown => {
                            pr.scroll = pr.scroll.saturating_add(1);
                            return UpdateOutcome::handled(Vec::new());
                        }
                        _ => return UpdateOutcome::ignored(),
                    }
                }
            }
        }
        match mouse.kind {
            MouseKind::ScrollUp => self.handle_key(KeyEvent::plain(KeyCode::Up), false),
            MouseKind::ScrollDown => self.handle_key(KeyEvent::plain(KeyCode::Down), false),
            _ => UpdateOutcome::ignored(),
        }
    }

    /// Handles one decoded terminal key event with explicit `is_repeat` flag.
    pub fn handle_key(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
        let from_start = self.screen == ScreenId::StartForm;
        let outcome = self.handle_key_on_screen(key, is_repeat);
        if matches!(self.screen, ScreenId::Settings | ScreenId::Providers) {
            self.start_form.return_from_setup |= from_start;
        } else if self.screen != ScreenId::EditorDiagnostics {
            self.start_form.return_from_setup = false;
        }
        self.forget_run_message_left_behind();
        outcome
    }

    fn handle_key_on_screen(&mut self, key: KeyEvent, is_repeat: bool) -> UpdateOutcome {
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
                                && self.runs.iter().any(|r| {
                                    &r.id == run_id
                                        && matches!(
                                            r.status,
                                            RunStatus::Running | RunStatus::Waiting
                                        )
                                })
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
                    self.last_error = None;
                    self.lifecycle_confirm = None;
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

        // Command palette (`:` / `Ctrl+K`) and `?` contextual keymap overlays intercept first.
        if self.palette.open {
            return self.handle_palette_key(key);
        }
        if self.show_help {
            return self.handle_help_key(key);
        }
        if key.code == KeyCode::Char('?')
            && self.screen == ScreenId::PlanReview
            && self
                .plan_review
                .as_ref()
                .is_some_and(|pr| pr.confirm.is_some())
        {
            self.show_help = true;
            self.help_scroll = 0;
            return UpdateOutcome::handled(Vec::new());
        }

        // Open palette or contextual help from any non-typing mode (never while typing text or confirming).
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
                self.space_chord = false;
                self.pending_g_prefix = false;
                self.palette.open = true;
                self.palette.query.clear();
                self.palette.selected = 0;
                return UpdateOutcome::handled(Vec::new());
            }
            if key.code == KeyCode::Char('?') && !self.space_chord {
                self.space_chord = false;
                self.pending_g_prefix = false;
                self.show_help = true;
                self.help_scroll = 0;
                return UpdateOutcome::handled(Vec::new());
            }
        }

        // A late response must not take focus away from a new selection or filter.
        if matches!(self.screen, ScreenId::Inbox | ScreenId::Runs)
            && matches!(
                key.code,
                KeyCode::Char('j' | 'k' | '/' | 'g' | 'G' | 's' | 't' | 'i' | '1'..='8')
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Esc
                    | KeyCode::Home
                    | KeyCode::End
            )
        {
            self.pending_open_run = None;
            self.pending_open_decision = None;
            self.pending_open_decision_run = None;
        }
        if !self.is_typing_mode()
            && key.code == KeyCode::Char('i')
            && matches!(
                self.screen,
                ScreenId::RunMap | ScreenId::LiveSession | ScreenId::PlanReview
            )
        {
            self.pending_open_run = None;
            self.pending_open_decision = None;
            self.pending_open_decision_run = None;
            self.screen = ScreenId::Inbox;
            return UpdateOutcome::handled(Vec::new());
        }

        let mut outcome = match self.screen {
            ScreenId::PlanReview => self.handle_plan_review_key(key, is_repeat),
            ScreenId::StartForm => self.handle_start_form_key(key),
            ScreenId::RunMap => self.handle_run_map_key(key),
            ScreenId::LiveSession => self.handle_live_session_key(key),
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
        };
        if outcome.handled {
            self.last_error = None;
        }
        outcome.effects.retain(|effect| {
            !matches!(effect, Effect::MarkDecisionOpened { .. })
                || (self.can(Method::DecisionMarkOpened)
                    && self
                        .plan_review
                        .as_ref()
                        .is_some_and(|pr| self.can_answer(&pr.decision)))
        });
        outcome
    }

    /// Returns `true` when any text input buffer or modal confirmation owns printable keys.
    #[must_use]
    pub fn is_typing_mode(&self) -> bool {
        self.filter_active
            || self.steering
            || self.editing_settings
            || self.knowledge.searching
            || (self.screen == ScreenId::StartForm && self.start_form.typing())
            || (self.screen == ScreenId::Migrations && self.migrations.confirm.is_some())
            || (self.screen == ScreenId::EditorDiagnostics
                && self
                    .editor_recovery
                    .as_ref()
                    .is_some_and(|r| r.confirm_discard))
            || self.plan_review.as_ref().is_some_and(|pr| {
                self.screen == ScreenId::PlanReview
                    && (pr.note_draft.is_some()
                        || pr.typing_question.is_some()
                        || pr.confirm.is_some())
            })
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
        if self.lifecycle_confirm.take().is_some() {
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
        if self.steering {
            self.steering = false;
            return true;
        }
        if self.editing_settings {
            self.editing_field = None;
            self.settings_edit_line.clear();
            self.editing_settings = false;
            return true;
        }
        if self.screen == ScreenId::StartForm && self.start_form.runner_picker.take().is_some() {
            return true;
        }
        if self.screen == ScreenId::StartForm && self.start_form.typing() {
            self.keep_start_edit();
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
                if pr.confirm.is_some() {
                    pr.disarm_confirm(None);
                    return true;
                }
            }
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
            KeyCode::Enter | KeyCode::Char('d' | 'm' | 'v' | 'l') => {
                let inbox = self.inbox();
                let Some(row) = inbox.rows.get(inbox.selected) else {
                    return UpdateOutcome::handled(Vec::new());
                };
                let run = row.run.clone();
                let decision = row.decision.map(|d| d.id.clone());
                let receipt = row.section == crate::inbox::Section::Receipt;
                let live =
                    row.has_session() && (decision.is_none() || key.code == KeyCode::Char('l'));
                self.inbox_selection = Some(row.key());
                self.detail_origin = ScreenId::Inbox;
                if key.code == KeyCode::Char('l') && !live {
                    self.notice = Some("No active session on this run.".into());
                    return UpdateOutcome::handled(Vec::new());
                }
                if key.code != KeyCode::Char('m') {
                    if live {
                        self.session_origin = ScreenId::Inbox;
                        self.screen = ScreenId::LiveSession;
                        self.set_active_run(Some(run.clone()));
                        return UpdateOutcome::handled(vec![Effect::GetRun { run_id: run.id }]);
                    }
                    if receipt {
                        let mut out = self.open_run_map(&run);
                        self.run_detail_tab = RunDetailTab::Receipt;
                        out.effects.push(Effect::GetRunReceipt {
                            run_id: run.id.clone(),
                        });
                        if key.code == KeyCode::Char('v')
                            && self.is_live()
                            && !self.is_in_maintenance()
                        {
                            out.effects.push(Effect::VerifyRun { run_id: run.id });
                        }
                        return out;
                    }
                    if let Some(decision_id) = decision {
                        self.set_active_run(Some(run.clone()));
                        self.pending_open_decision = Some(decision_id.clone());
                        return UpdateOutcome::handled(vec![Effect::GetDecision {
                            run_id: run.id,
                            decision_id,
                        }]);
                    }
                }
                self.open_run_map(&run)
            }
            KeyCode::Char('s') => self.open_start_form(),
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
                KeyCode::Char('m') => self.open_selected_run_map(),
                KeyCode::Char('v') => {
                    if let Some(run) = self.selected_run().cloned() {
                        if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                            self.set_active_run(Some(run.clone()));
                            self.session_origin = ScreenId::Runs;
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
                            return UpdateOutcome::handled(vec![quick_grant(run.id)]);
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
                foreground: None,
            },
            KeyCode::Char(' ') | KeyCode::Char('.') => {
                self.space_chord = true;
                UpdateOutcome::handled(Vec::new())
            }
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

    fn handle_start_form_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.start_form.starting.is_some()
            && !matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
        {
            self.notice = Some(
                "Starting the run; the form holds still until the run exists or the daemon refuses it."
                    .to_string(),
            );
            return UpdateOutcome::handled(Vec::new());
        }
        if let Some(text) = &mut self.start_form.editing {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => {
                    return UpdateOutcome::handled(self.commit_start_edit());
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Backspace => text.backspace(),
                KeyCode::Left => text.move_left(),
                KeyCode::Right => text.move_right(),
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    text.insert_char(c);
                }
                _ => {}
            }
            return UpdateOutcome::handled(Vec::new());
        }

        if self.start_form.runner_picker.is_none()
            && key.code == KeyCode::Char('X')
            && !self.start_form.runners.is_empty()
        {
            self.start_form.runners.clear();
            return UpdateOutcome::handled(self.ask_if_changed());
        }
        if self.start_form.runner_picker.is_some() || key.code == KeyCode::Char('p') {
            return self.handle_runner_key(key);
        }
        let fields = self.start_form_fields();
        let cur_idx = fields
            .iter()
            .position(|f| *f == self.start_form.active_field())
            .unwrap_or(0);
        let half_page = usize::from((self.viewport.1 / 2).max(4));

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pending_workflow_edit = None;
                self.pending_config_edit = None;
                self.screen = if self.restore_start_form() {
                    ScreenId::RunMap
                } else {
                    self.detail_origin
                };
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                if !fields.is_empty() {
                    let next = (cur_idx + 1) % fields.len();
                    self.start_form.focus = fields.get(next).cloned();
                    self.start_form.follow_focus = true;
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
                    self.start_form.focus = fields.get(prev).cloned();
                    self.start_form.follow_focus = true;
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.start_form.follow_focus = false;
                self.start_form.scroll = self.start_form.scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.start_form.follow_focus = false;
                self.start_form.scroll = self.start_form.scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                self.start_form.follow_focus = false;
                self.start_form.scroll = self.start_form.scroll.saturating_add(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                self.start_form.follow_focus = false;
                self.start_form.scroll = self.start_form.scroll.saturating_sub(half_page);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('J') => {
                self.start_form.follow_focus = false;
                self.start_form.scroll = self.start_form.scroll.saturating_add(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('K') => {
                self.start_form.follow_focus = false;
                self.start_form.scroll = self.start_form.scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('i') => {
                self.begin_start_edit();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('I') => {
                let has_init = self
                    .start_form_remediations()
                    .iter()
                    .any(|r| matches!(r, RemediationAction::InitProject));
                if !has_init {
                    return UpdateOutcome::ignored();
                }
                self.arm_project_init_confirm()
            }
            KeyCode::Char('v') => {
                let has_init = self
                    .start_form_remediations()
                    .iter()
                    .any(|r| matches!(r, RemediationAction::InitProject));
                if has_init && self.is_admin() && self.init_preview.is_some() {
                    self.start_form.show_init_yaml = !self.start_form.show_init_yaml;
                    self.start_form.follow_focus = false;
                    return UpdateOutcome::handled(Vec::new());
                }
                UpdateOutcome::ignored()
            }
            KeyCode::Char('C') => {
                let rem = self.start_form_remediations();
                let target_scope = rem
                    .iter()
                    .find_map(|action| match action {
                        RemediationAction::EditConfig { scope } => {
                            Self::editable_settings_scope(scope)
                        }
                        RemediationAction::InitProject if !self.is_admin() => {
                            Some(SettingsScope::Project)
                        }
                        _ => None,
                    })
                    .unwrap_or(SettingsScope::Project);
                self.open_settings_scope(target_scope)
            }
            KeyCode::Char('M') => self.jump_cockpit_screen('M'),
            KeyCode::Char('P') => self.jump_cockpit_screen('7'),
            KeyCode::Char('r') => {
                let mut effects = vec![Effect::GetDaemonStatus];
                if !self.is_in_maintenance() {
                    if self.workflows.is_empty() {
                        effects.push(Effect::ListWorkflows);
                    }
                    effects.extend(self.trigger_start_preflight());
                } else {
                    effects.push(Effect::LoadMigrationPlan);
                }
                UpdateOutcome::handled(effects)
            }
            KeyCode::Char('g') => {
                let gate_idx = match self.start_form.active_field() {
                    StartField::Gate(i) => i,
                    _ => 0,
                };
                UpdateOutcome::handled(self.choose_start_gate(gate_idx, true))
            }
            KeyCode::Char('e') => self.request_edit_active_workflow(),
            KeyCode::Char('j') | KeyCode::Down => match self.start_form.active_field() {
                StartField::Workflow => self.step_start_workflow(1),
                StartField::Gate(i) => UpdateOutcome::handled(self.choose_start_gate(i, true)),
                _ => {
                    if !fields.is_empty() {
                        let next = (cur_idx + 1) % fields.len();
                        self.start_form.focus = fields.get(next).cloned();
                        self.start_form.follow_focus = true;
                    }
                    UpdateOutcome::handled(Vec::new())
                }
            },
            KeyCode::Right | KeyCode::Char(' ') => match self.start_form.active_field() {
                StartField::Workflow => self.step_start_workflow(1),
                StartField::Gate(i) => UpdateOutcome::handled(self.choose_start_gate(i, true)),
                StartField::Input(name) if self.is_choice_input(&name) => {
                    let step = if key.code == KeyCode::Right {
                        ChoiceMove::Right
                    } else {
                        ChoiceMove::Next
                    };
                    UpdateOutcome::handled(self.choose_start_input(&name, step))
                }
                _ => {
                    if !fields.is_empty() {
                        let next = (cur_idx + 1) % fields.len();
                        self.start_form.focus = fields.get(next).cloned();
                        self.start_form.follow_focus = true;
                    }
                    UpdateOutcome::handled(Vec::new())
                }
            },
            KeyCode::Char('k') | KeyCode::Up => match self.start_form.active_field() {
                StartField::Workflow => self.step_start_workflow(-1),
                StartField::Gate(i) => UpdateOutcome::handled(self.choose_start_gate(i, false)),
                _ => {
                    if !fields.is_empty() {
                        let prev = if cur_idx == 0 {
                            fields.len() - 1
                        } else {
                            cur_idx - 1
                        };
                        self.start_form.focus = fields.get(prev).cloned();
                        self.start_form.follow_focus = true;
                    }
                    UpdateOutcome::handled(Vec::new())
                }
            },
            KeyCode::Left => match self.start_form.active_field() {
                StartField::Workflow => self.step_start_workflow(-1),
                StartField::Gate(i) => UpdateOutcome::handled(self.choose_start_gate(i, false)),
                StartField::Input(name) if self.is_choice_input(&name) => {
                    UpdateOutcome::handled(self.choose_start_input(&name, ChoiceMove::Left))
                }
                _ => {
                    if !fields.is_empty() {
                        let prev = if cur_idx == 0 {
                            fields.len() - 1
                        } else {
                            cur_idx - 1
                        };
                        self.start_form.focus = fields.get(prev).cloned();
                        self.start_form.follow_focus = true;
                    }
                    UpdateOutcome::handled(Vec::new())
                }
            },
            KeyCode::Enter => self.press_start(),
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_run_map_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.steering {
            return self.handle_steer_input_key(key);
        }
        if self.run_detail_tab == RunDetailTab::Voice
            && (matches!(
                key.code,
                KeyCode::Char('j' | 'k' | 'G' | 'g' | 't')
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
            ) || (matches!(key.code, KeyCode::Char('d' | 'u'))
                && key.modifiers.contains(KeyModifiers::CONTROL)))
        {
            return self.handle_live_session_key(key);
        }
        let Some(run) = self.active_run.clone() else {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'h')) {
                self.screen = self.detail_origin;
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                return UpdateOutcome::handled(Vec::new());
            }
            return UpdateOutcome::ignored();
        };
        let half_page = usize::from((self.viewport.1 / 2).max(4));

        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'h') => {
                self.screen = self.detail_origin;
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                self.run_detail_tab = self.run_detail_tab.next();
                self.dag_scroll = 0;
                self.receipt_scroll = 0;
                self.events_scroll = 0;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('1') => {
                self.run_detail_tab = RunDetailTab::Dag;
                self.dag_scroll = 0;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('2') => {
                self.run_detail_tab = RunDetailTab::Voice;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('3') => {
                self.run_detail_tab = RunDetailTab::Receipt;
                self.receipt_scroll = 0;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('4') => {
                self.run_detail_tab = RunDetailTab::Events;
                self.events_scroll = 0;
                UpdateOutcome::handled(self.fetch_effects_for_run_detail_tab(&run))
            }
            KeyCode::Char('j') | KeyCode::Down => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => {
                        if !run.route.nodes.is_empty() {
                            self.selected_node = (self.selected_node + 1)
                                .min(run.route.nodes.len().saturating_sub(1));
                        }
                    }
                    RunDetailTab::Receipt => {
                        self.receipt_scroll = self.receipt_scroll.saturating_add(1);
                    }
                    RunDetailTab::Events => {
                        self.events_scroll = self.events_scroll.saturating_add(1);
                    }
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => {
                        self.selected_node = self.selected_node.saturating_sub(1);
                    }
                    RunDetailTab::Receipt => {
                        self.receipt_scroll = self.receipt_scroll.saturating_sub(1);
                    }
                    RunDetailTab::Events => {
                        self.events_scroll = self.events_scroll.saturating_sub(1);
                    }
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('J') if self.run_detail_tab == RunDetailTab::Dag => {
                self.dag_scroll = self.dag_scroll.saturating_add(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('K') if self.run_detail_tab == RunDetailTab::Dag => {
                self.dag_scroll = self.dag_scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => {
                        self.dag_scroll = self.dag_scroll.saturating_add(half_page);
                    }
                    RunDetailTab::Receipt => {
                        self.receipt_scroll = self.receipt_scroll.saturating_add(half_page);
                    }
                    RunDetailTab::Events => {
                        self.events_scroll = self.events_scroll.saturating_add(half_page);
                    }
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => {
                        self.dag_scroll = self.dag_scroll.saturating_sub(half_page);
                    }
                    RunDetailTab::Receipt => {
                        self.receipt_scroll = self.receipt_scroll.saturating_sub(half_page);
                    }
                    RunDetailTab::Events => {
                        self.events_scroll = self.events_scroll.saturating_sub(half_page);
                    }
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Home => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => self.dag_scroll = 0,
                    RunDetailTab::Receipt => self.receipt_scroll = 0,
                    RunDetailTab::Events => self.events_scroll = 0,
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::End | KeyCode::Char('G')
                if matches!(
                    self.run_detail_tab,
                    RunDetailTab::Receipt | RunDetailTab::Events
                ) =>
            {
                match self.run_detail_tab {
                    RunDetailTab::Receipt => self.receipt_scroll = usize::MAX,
                    RunDetailTab::Events => self.events_scroll = usize::MAX,
                    _ => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => {
                        if !run.route.nodes.is_empty() {
                            self.selected_node = self
                                .selected_node
                                .saturating_add(half_page)
                                .min(run.route.nodes.len().saturating_sub(1));
                        }
                    }
                    RunDetailTab::Receipt => {
                        self.receipt_scroll = self.receipt_scroll.saturating_add(half_page);
                    }
                    RunDetailTab::Events => {
                        self.events_scroll = self.events_scroll.saturating_add(half_page);
                    }
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                match self.run_detail_tab {
                    RunDetailTab::Dag => {
                        self.selected_node = self.selected_node.saturating_sub(half_page);
                    }
                    RunDetailTab::Receipt => {
                        self.receipt_scroll = self.receipt_scroll.saturating_sub(half_page);
                    }
                    RunDetailTab::Events => {
                        self.events_scroll = self.events_scroll.saturating_sub(half_page);
                    }
                    RunDetailTab::Voice => {}
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('e') => self.request_edit_workflow_by_name(&run.workflow),
            KeyCode::Char('D') => {
                if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
                    self.say_about_run(&run.id, RunWords::said("Stop run before deleting."));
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
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') => self.open_decision_for_run(&run),
            KeyCode::Char('v') if self.run_detail_tab == RunDetailTab::Receipt => {
                if run.receipt.is_some() && self.can(Method::RunVerify) {
                    self.verifications.remove(&run.id);
                    return UpdateOutcome::handled(vec![Effect::VerifyRun { run_id: run.id }]);
                }
                self.notice = Some("Receipt verification is unavailable.".into());
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('v') => {
                self.session_origin = ScreenId::RunMap;
                self.screen = ScreenId::LiveSession;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('m') if self.session_control(Method::SessionSteer) => {
                self.session_action(false)
            }
            KeyCode::Char('!') if self.session_control(Method::SessionInterrupt) => {
                self.session_action(true)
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
            KeyCode::Char('u') => self.confirm_run_control(run, false),
            KeyCode::Char('C') => self.start_correction(&run),
            KeyCode::Char('g') => {
                if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                    UpdateOutcome::handled(vec![quick_grant(run.id)])
                } else {
                    self.say_about_run(
                        &run.id,
                        RunWords::said("Cannot grant tokens to a finished or closed run."),
                    );
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('y') => {
                if !matches!(run.status, RunStatus::Finished | RunStatus::Closed) {
                    UpdateOutcome::handled(vec![Effect::SyncRun { run_id: run.id }])
                } else {
                    self.say_about_run(
                        &run.id,
                        RunWords::said("Cannot sync a finished or closed run."),
                    );
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('x') => self.confirm_run_control(run, true),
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
                    self.say_about_run(
                        &run.id,
                        RunWords::said("Run is already finished or closed."),
                    );
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('r') => {
                if self.connection.resyncing || !self.connection.connected {
                    return UpdateOutcome::handled(vec![Effect::ListRuns { all: true }]);
                }
                let mut effects = vec![Effect::GetRun {
                    run_id: run.id.clone(),
                }];
                if let Some(eff) = self.request_run_graph_if_idle(&run.workflow, &run.id) {
                    effects.push(eff);
                }
                UpdateOutcome::handled(effects)
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn set_active_run(&mut self, run: Option<RunView>) {
        if self.active_run.as_ref().map(|r| &r.id) != run.as_ref().map(|r| &r.id) {
            self.steering = false;
            self.voice.clear();
            self.voice_tools_open = false;
            self.voice_scroll = 0;
            self.voice_tailing = true;
            self.voice_unread_below = 0;
            self.dag_scroll = 0;
            self.receipt_scroll = 0;
            self.events_scroll = 0;
        }
        self.active_run = run;
    }

    /// Join text before wrapping so a provider fragment never forces a line break.
    pub(crate) fn voice_lines(&self, width: usize) -> Vec<String> {
        let mut rows = Vec::new();
        let mut previous = None;
        let mut row = String::new();
        let mut messages = self.voice.iter().peekable();
        while let Some(msg) = messages.next() {
            let cursor = msg.cursor();
            if msg.tool_call.is_some() {
                if !row.is_empty() {
                    rows.extend(crate::geometry::hard_wrap_tokens(&row, width));
                    row.clear();
                }
                let mut calls = vec![msg];
                while let Some(next) = messages.next_if(|m| cursor.groups_with(&m.cursor())) {
                    calls.push(next);
                }
                self.tool_lines(&calls, width, &mut rows);
                previous = None;
                continue;
            }
            if !previous
                .as_ref()
                .is_some_and(|prev| cursor.continues_prose(prev))
            {
                if !row.is_empty() {
                    rows.extend(crate::geometry::hard_wrap_tokens(&row, width));
                }
                row = format!("[#{} {}] ", msg.seq, msg.kind);
                if let Some(run) = self.active_run.as_ref().filter(|r| r.sessions.len() > 1) {
                    if let Some(agent) = run.sessions.iter().find(|a| a.id == msg.session_id) {
                        row.push_str(&format!("{} / visit {}  ", agent.node, agent.visit));
                    }
                }
            }
            row.push_str(&msg.text);
            previous = Some(cursor);
        }
        if !row.is_empty() {
            rows.extend(crate::geometry::hard_wrap_tokens(&row, width));
        }
        rows
    }

    fn tool_lines(&self, calls: &[&VoiceMessage], width: usize, rows: &mut Vec<String>) {
        use yunta_render::voice::{details, duration, preview, status, Group};
        let Some(first) = calls.first() else { return };
        let mut group = Group::default();
        for msg in calls {
            group.add(status(&msg.kind));
        }
        let agent = self
            .active_run
            .as_ref()
            .filter(|r| r.sessions.len() > 1)
            .and_then(|r| r.sessions.iter().find(|a| a.id == first.session_id))
            .map(|a| format!("{} / visit {}  ", a.node, a.visit))
            .unwrap_or_default();
        if group.count > 1 {
            rows.extend(crate::geometry::hard_wrap_tokens(
                &format!("{agent}{}", group.summary()),
                width,
            ));
        }
        for msg in calls {
            let Some(tool) = msg.tool_call.as_ref() else {
                continue;
            };
            let state = status(&msg.kind);
            if group.count > 1 && !self.voice_tools_open && state == "finished" {
                continue;
            }
            let time = tool
                .duration_ms
                .map(|n| format!(" · {}", duration(n)))
                .unwrap_or_default();
            let prefix = if group.count > 1 { "  " } else { &agent };
            let mut line = format!("{prefix}[{state}{time}] ");
            if self.voice_tools_open {
                line.push_str(&details(tool, state));
            } else {
                line.push_str(&tool.name);
                let summary = preview(tool);
                if !summary.is_empty() {
                    line.push(' ');
                    line.push_str(&crate::geometry::truncate_to_width(
                        &summary,
                        width / 2,
                        "…",
                    ));
                }
                if let Some(issue) = tool
                    .result
                    .as_deref()
                    .filter(|_| state == "failed")
                    .and_then(|s| s.lines().next())
                {
                    line.push_str(" · ");
                    line.push_str(&crate::geometry::truncate_to_width(issue, width, "…"));
                }
            }
            rows.extend(crate::geometry::hard_wrap_tokens(&line, width));
        }
    }

    fn voice_tail_start(&self) -> usize {
        // Both voice panes reserve a two-line header, a status bar and a border.
        let width = usize::from(self.viewport.0.saturating_sub(2)).max(1);
        let height = usize::from(self.viewport.1.saturating_sub(5)).max(1);
        self.voice_lines(width).len().saturating_sub(height)
    }

    pub(crate) fn session_control(&self, method: Method) -> bool {
        self.can(method) && self.is_live() && !self.is_in_maintenance()
    }

    fn handle_live_session_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        if self.steering {
            return self.handle_steer_input_key(key);
        }
        match key.code {
            KeyCode::Char('t') if key.modifiers.is_empty() => {
                self.voice_tools_open = !self.voice_tools_open;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Esc | KeyCode::Char('q' | 'h') => {
                self.screen = self.session_origin;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(action @ ('x' | 'u')) if key.modifiers.is_empty() => {
                if let Some(run) = self.active_run.clone() {
                    return self.confirm_run_control(run, action == 'x');
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('m') if self.session_control(Method::SessionSteer) => {
                self.session_action(false)
            }
            KeyCode::Char('!') if self.session_control(Method::SessionInterrupt) => {
                self.session_action(true)
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if self.voice_tailing {
                    self.voice_scroll = self.voice_tail_start();
                }
                self.voice_tailing = false;
                self.voice_scroll = self.voice_scroll.saturating_sub(1);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let tail = self.voice_tail_start();
                if self.voice_tailing {
                    self.voice_scroll = tail;
                } else {
                    self.voice_scroll = self.voice_scroll.saturating_add(1).min(tail);
                    if self.voice_scroll == tail {
                        self.voice_tailing = true;
                        self.voice_unread_below = 0;
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                let half = usize::from((self.viewport.1 / 2).max(4));
                if self.voice_tailing {
                    self.voice_scroll = self.voice_tail_start();
                }
                self.voice_tailing = false;
                self.voice_scroll = self.voice_scroll.saturating_sub(half);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                let half = usize::from((self.viewport.1 / 2).max(4));
                let tail = self.voice_tail_start();
                if self.voice_tailing {
                    self.voice_scroll = tail;
                } else {
                    self.voice_scroll = self.voice_scroll.saturating_add(half).min(tail);
                    if self.voice_scroll == tail {
                        self.voice_tailing = true;
                        self.voice_unread_below = 0;
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let half = usize::from((self.viewport.1 / 2).max(4));
                if self.voice_tailing {
                    self.voice_scroll = self.voice_tail_start();
                }
                self.voice_tailing = false;
                self.voice_scroll = self.voice_scroll.saturating_sub(half);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let half = usize::from((self.viewport.1 / 2).max(4));
                let tail = self.voice_tail_start();
                if self.voice_tailing {
                    self.voice_scroll = tail;
                } else {
                    self.voice_scroll = self.voice_scroll.saturating_add(half).min(tail);
                    if self.voice_scroll == tail {
                        self.voice_tailing = true;
                        self.voice_unread_below = 0;
                    }
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.voice_tailing = false;
                self.voice_scroll = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.voice_tailing = true;
                self.voice_unread_below = 0;
                self.voice_scroll = 0;
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn focus_incident(run: &RunView) -> usize {
        let nodes = &run.route.nodes;
        nodes
            .iter()
            .position(|n| {
                n.parked_by.is_some() || run.decisions.iter().any(|d| d.open && d.node == n.path)
            })
            .or_else(|| {
                nodes
                    .iter()
                    .position(|n| matches!(n.status.as_str(), "failed" | "running" | "waiting"))
            })
            .unwrap_or(0)
    }

    pub(crate) fn live_target(&self) -> Option<&yunta_protocol::views::SessionView> {
        let run = self.active_run.as_ref()?;
        let mut live = run
            .sessions
            .iter()
            .filter(|a| a.active && !a.parked && run.status == RunStatus::Running);
        let first = live.next()?;
        if live.next().is_none() {
            return Some(first);
        }
        let node = run.route.nodes.get(self.selected_node)?;
        let mut here = run
            .sessions
            .iter()
            .filter(|a| a.active && !a.parked && a.node == node.path);
        let agent = here.next()?;
        here.next().is_none().then_some(agent)
    }

    fn session_action(&mut self, interrupt: bool) -> UpdateOutcome {
        let Some((run_id, session_id, visit)) = self
            .active_run
            .as_ref()
            .zip(self.live_target())
            .map(|(r, a)| (r.id.clone(), a.id.clone(), a.visit))
        else {
            self.notice = Some("Select one active agent in the run map first.".into());
            return UpdateOutcome::handled(vec![]);
        };
        if interrupt {
            return UpdateOutcome::handled(vec![Effect::InterruptSession { run_id, session_id }]);
        }
        let key = (run_id, session_id, visit);
        if self.steer_visit.as_ref() != Some(&key) {
            if let Some(old) = self.steer_visit.take() {
                if !self.steer_input.as_str().is_empty() {
                    self.steer_drafts.insert(
                        old,
                        std::mem::replace(&mut self.steer_input, TextEditBuffer::new()),
                    );
                }
            }
            self.steer_input = self.steer_drafts.remove(&key).unwrap_or_default();
            self.steer_visit = Some(key);
        }
        self.steering = true;
        self.run_detail_tab = RunDetailTab::Voice;
        UpdateOutcome::handled(vec![])
    }

    pub(crate) fn draft_agent(&self) -> Option<&yunta_protocol::views::SessionView> {
        let (id, target, visit) = self.steer_visit.as_ref()?;
        let run = self.active_run.as_ref()?;
        run.sessions.iter().find(|a| {
            &run.id == id
                && run.status == RunStatus::Running
                && a.active
                && !a.parked
                && &a.id == target
                && a.visit == *visit
        })
    }

    fn handle_steer_input_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        match key.code {
            KeyCode::Esc => {
                self.steering = false;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Enter => {
                if !self.session_control(Method::SessionSteer) {
                    self.notice = Some("Check your access and connection before sending.".into());
                    return UpdateOutcome::handled(Vec::new());
                }
                let Some(session_id) = self.draft_agent().map(|a| a.id.clone()) else {
                    self.notice = Some(
                        "This visit ended. Draft kept. Press Esc to return to the map.".into(),
                    );
                    return UpdateOutcome::handled(vec![]);
                };
                self.steering = false;
                let text = self.steer_input.as_str().trim().to_string();
                self.steer_input.clear();
                if text.is_empty() {
                    return UpdateOutcome::handled(Vec::new());
                }
                if let Some(run) = &self.active_run {
                    return UpdateOutcome::handled(vec![Effect::SteerSession {
                        session_id,
                        run_id: run.id.clone(),
                        text,
                    }]);
                }
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.steer_input.clear();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Left => {
                self.steer_input.move_left();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Right => {
                self.steer_input.move_right();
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
        let connected = self.connection.connected && !self.connection.resyncing;
        let can_decide = self
            .plan_review
            .as_ref()
            .is_some_and(|pr| self.can_answer(&pr.decision));
        let can_note = can_decide && self.can(Method::DecisionNote);

        let Some(pr) = &mut self.plan_review else {
            self.screen = ScreenId::RunMap;
            return UpdateOutcome::handled(Vec::new());
        };

        // 1. Inline note composer captures keys first.
        if pr.note_draft.is_some() {
            return match key.code {
                KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    UpdateOutcome {
                        foreground: Some(Foreground::EditNote),
                        ..UpdateOutcome::handled(Vec::new())
                    }
                }
                KeyCode::Esc => {
                    pr.cancel_note_keep_draft();
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Enter => {
                    if !can_note || !connected || !pr.decision.open || !pr.review_rev_verified {
                        pr.validation_error = Some(
                            "Draft kept. Refresh the decision and check access before sending."
                                .into(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    let effects = pr
                        .submit_note(&mut self.next_note_submission_id)
                        .into_iter()
                        .collect();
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
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(draft) = &mut pr.note_draft {
                        draft.buffer.clear();
                    }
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
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(buf) = &mut pr.typing_question {
                        buf.clear();
                    }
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
                        .commit_confirm(is_repeat, terminal_focused, connected && can_decide)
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
                        .is_some_and(|c| c.remaining_lines() > 0 && c.letters_scroll()) =>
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
                        .is_some_and(|c| c.footer_scroll > 0 && c.letters_scroll()) =>
                {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.scroll_up();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.answer_text.clear();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Left => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.answer_text.move_left();
                    }
                    UpdateOutcome::handled(Vec::new())
                }
                KeyCode::Right => {
                    if let Some(confirm) = &mut pr.confirm {
                        confirm.answer_text.move_right();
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
                    self.screen = self.review_origin;
                    UpdateOutcome::handled(Vec::new())
                }
            }
            KeyCode::Char('q') => {
                self.screen = ScreenId::RunMap;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Tab => {
                pr.next_place();
                let eff = pr.mark_active_place_effect();
                UpdateOutcome::handled(vec![eff])
            }
            KeyCode::BackTab => {
                pr.prev_place();
                let eff = pr.mark_active_place_effect();
                UpdateOutcome::handled(vec![eff])
            }
            KeyCode::Char(']') => {
                pr.next_place();
                let eff = pr.mark_active_place_effect();
                UpdateOutcome::handled(vec![eff])
            }
            KeyCode::Char('[') => {
                pr.prev_place();
                let eff = pr.mark_active_place_effect();
                UpdateOutcome::handled(vec![eff])
            }
            KeyCode::Char('f') => {
                let effs = if pr.jump_to_place(PlanPlaceKind::Findings) {
                    vec![pr.mark_active_place_effect()]
                } else {
                    Vec::new()
                };
                UpdateOutcome::handled(effs)
            }
            KeyCode::Char('b') => {
                let effs = if pr.jump_to_place(PlanPlaceKind::TheChange) {
                    vec![pr.mark_active_place_effect()]
                } else {
                    Vec::new()
                };
                UpdateOutcome::handled(effs)
            }
            KeyCode::Char('Q') => {
                let effect = pr
                    .jump_to_place(PlanPlaceKind::Questions)
                    .then(|| pr.mark_active_place_effect());
                UpdateOutcome::handled(effect.into_iter().collect())
            }
            KeyCode::Char(c @ ('p' | 'w')) => {
                let mut effects = Vec::new();
                if !matches!(pr.active_place_kind(), PlanPlaceKind::Task(_))
                    && pr.jump_to_place(PlanPlaceKind::Task(0))
                {
                    effects.push(pr.mark_active_place_effect());
                }
                if c == 'p' {
                    pr.toggle_proof();
                } else {
                    pr.next_file();
                }
                UpdateOutcome::handled(effects)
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
            KeyCode::Char('r') => {
                let run_id = pr.decision.run.clone();
                self.decision_rev_retry_count = 0;
                self.decision_rev_retry_target = None;
                if self.connection.resyncing || !self.connection.connected {
                    UpdateOutcome::handled(vec![Effect::ListRuns { all: true }])
                } else {
                    let mut effects = vec![Effect::GetRun { run_id }];
                    effects.extend(pr.ask_read(connected));
                    UpdateOutcome::handled(effects)
                }
            }
            KeyCode::Char('n') => {
                pr.begin_note();
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char(d @ ('1'..='9' | 'a' | 'x')) => {
                let digit = if d.is_ascii_digit() {
                    usize::from(u8::try_from(d).unwrap_or(b'1') - b'0')
                } else if !in_questions && key.modifiers.is_empty() {
                    let Some(digit) = pr.option_shortcut(d) else {
                        return UpdateOutcome::ignored();
                    };
                    digit
                } else {
                    return UpdateOutcome::ignored();
                };
                if in_questions && !pr.focus_decision_bar && pr.active_question_is_choice() {
                    if !pr.select_choice_digit(digit) {
                        pr.validation_error = Some(format_plan_review_message(
                            PlanReviewMessage::QuestionChoiceOutOfRange(digit),
                        ));
                    }
                    return UpdateOutcome::handled(Vec::new());
                }
                if !can_decide || !connected {
                    pr.validation_error = Some("Read only. Check access and connection.".into());
                    return UpdateOutcome::handled(Vec::new());
                }
                UpdateOutcome::handled(pr.press_option(digit, connected).into_iter().collect())
            }
            _ => UpdateOutcome::ignored(),
        }
    }

    fn handle_settings_key(&mut self, key: KeyEvent) -> UpdateOutcome {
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
                    let cfg = self.config_state_mut(scope);
                    if !cfg.source.is_empty() && !cfg.source.ends_with('\n') {
                        cfg.source.push('\n');
                    }
                    cfg.source.push_str(&line);
                    cfg.source.push('\n');
                    cfg.dirty = true;
                    UpdateOutcome::handled(cfg.rebuild_fields(scope).into_iter().collect())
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
                if self.start_form.return_from_setup {
                    if self.project_config.saving || self.person_config.saving {
                        self.notice = Some(
                            "Wait for the save to finish before rechecking this launch.".into(),
                        );
                        return UpdateOutcome::handled(Vec::new());
                    }
                    if self.project_config.dirty || self.person_config.dirty {
                        self.notice =
                            Some("Draft preserved. The check uses saved settings.".into());
                    }
                    return self.prepare_start_form();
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
                } else if scope == SettingsScope::Project
                    && self.project_config.revision.is_none()
                    && self.is_admin()
                    && self.init_preview.is_none()
                    && !self.init_preview_loading
                {
                    self.init_preview_loading = true;
                    effects.push(Effect::PreviewProjectInit);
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
                if self.connected_role.is_some() && !self.is_admin() {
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
                if !self.is_admin() {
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
                let cfg = self.config_state(scope);
                if !cfg.loaded {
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
                let source = if cfg.source.trim().is_empty() {
                    "version: 1\n".to_string()
                } else {
                    cfg.source.clone()
                };
                let expected_revision = cfg.revision.clone();
                self.config_state_mut(scope).saving = true;
                self.previous_screen_before_editor = ScreenId::Settings;
                UpdateOutcome::handled(vec![Effect::CheckConfig {
                    scope,
                    source,
                    expected_revision,
                }])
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
                self.arm_project_init_confirm()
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
        let effects = self.take_news(news);
        self.forget_run_message_left_behind();
        effects
    }

    fn take_news(&mut self, news: News) -> Vec<Effect> {
        let mut effects = Vec::new();
        match news {
            News::ConnectedRole(role) => {
                let was_admin = self.is_admin();
                let changed = self.connected_role != role;
                self.connected_role = role;
                if changed {
                    if let Some(pr) = &mut self.plan_review {
                        pr.review_rev_verified = false;
                        pr.disarm_confirm(Some(
                            "Access changed. Review the current decision again.".into(),
                        ));
                        effects.push(Effect::GetDecision {
                            run_id: pr.decision.run.clone(),
                            decision_id: pr.decision.id.clone(),
                        });
                    }
                }
                if !self.is_admin() {
                    self.migrations.disarm_confirm();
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
                    && self.init_preview.is_none()
                    && !self.init_preview_loading
                {
                    let needs_start_preview = self.screen == ScreenId::StartForm
                        && self
                            .start_form_remediations()
                            .iter()
                            .any(|r| matches!(r, RemediationAction::InitProject));
                    let needs_settings_preview = self.screen == ScreenId::Settings
                        && self.settings_scope == SettingsScope::Project
                        && self.project_config.loaded
                        && self.project_config.revision.is_none();
                    if needs_start_preview || needs_settings_preview {
                        self.init_preview_loading = true;
                        effects.push(Effect::PreviewProjectInit);
                    }
                }
            }
            News::PreflightLoaded { request_id, report } => {
                if request_id != self.start_form.preflight_seq {
                    return effects;
                }
                self.start_form.preflight_loading = false;
                self.start_form.preflight_error = None;
                effects.extend(self.take_start_report(report));
            }
            News::PreflightFailed { request_id, error } => {
                if request_id != self.start_form.preflight_seq {
                    return effects;
                }
                self.start_form.preflight_loading = false;
                self.start_form.preflight = None;
                let is_maint = error.code == ErrorCode::Unavailable
                    && error.rule.as_deref() == Some("migration_required");
                self.start_form.preflight_error = Some(error);
                if is_maint && !self.is_in_maintenance() {
                    effects.push(Effect::GetDaemonStatus);
                    effects.push(Effect::LoadMigrationPlan);
                }
            }
            News::StartRunFailed(err) => {
                self.start_form.starting = None;
                if let Some(report) = PreflightReport::of_refusal(&err) {
                    self.start_form.start_error = None;
                    effects.extend(self.take_start_report(report));
                    self.start_form.scroll = 0;
                    self.start_form.follow_focus = false;
                    self.focus_first_issue_field();
                    return effects;
                }
                let rule = err.rule.clone();
                self.start_form.start_error = Some(err.clone());
                self.start_form.scroll = 0;
                self.start_form.follow_focus = false;
                self.last_error = Some(err);
                if rule.as_deref() == Some("project_not_initialized")
                    && self.is_admin()
                    && self.init_preview.is_none()
                    && !self.init_preview_loading
                {
                    self.init_preview_loading = true;
                    effects.push(Effect::PreviewProjectInit);
                } else if rule.as_deref() == Some("migration_required") && !self.is_in_maintenance()
                {
                    effects.push(Effect::GetDaemonStatus);
                    effects.push(Effect::LoadMigrationPlan);
                }
            }
            News::ProjectInitPreviewed(view) => {
                self.init_preview_loading = false;
                self.init_preview = Some(view);
            }
            News::ProjectInitialized(view) => {
                self.init_applying = false;
                self.init_preview = Some(view.clone());
                self.project_config.dirty = false;
                self.start_form.preflight = None;
                self.start_form.start_error = None;
                self.start_form.preflight_error = None;
                self.last_error = None;
                self.notice = Some(format!(
                    "Initialized project config ({}; test: {}).",
                    view.primary_provider, view.test_command
                ));
                effects.push(self.fetch_effect_for_settings_scope(SettingsScope::Project));
                effects.push(Effect::ListWorkflows);
                effects.push(Effect::LoadMigrationPlan);
                if self.screen == ScreenId::StartForm {
                    effects.extend(self.trigger_start_preflight());
                }
            }
            News::ProjectInitFailed { dry_run, error } => {
                if dry_run {
                    self.init_preview_loading = false;
                    self.notice = Some(format!("Project init preview failed: {}", error.fix));
                } else {
                    self.init_applying = false;
                    self.last_error = Some(error);
                }
            }
            News::MigrationPlanLoaded(plan) => {
                self.migrations.loading = false;
                self.migrations.error = None;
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
                        effects.push(Effect::ListWorkflows);
                    }
                    if self.screen == ScreenId::StartForm {
                        effects.extend(self.trigger_start_preflight());
                    }
                }
            }
            News::MigrationFailed(err) => {
                self.migrations.loading = false;
                self.migrations.applying = false;
                self.migrations.disarm_confirm();
                self.migrations.error = Some(err.clone());
                self.last_error = Some(err);
            }
            News::ProviderModelsLoaded(catalogs) => {
                self.provider_models_loaded = true;
                self.provider_models_error = None;
                self.provider_models = catalogs;
                let total = self.provider_ids().len();
                if total == 0 {
                    self.selected_provider = 0;
                } else {
                    self.selected_provider = self.selected_provider.min(total - 1);
                }
            }
            News::ProviderModelsFailed(err) => {
                if !(err.code == ErrorCode::Unavailable
                    && err.rule.as_deref() == Some("migration_required"))
                {
                    self.provider_models_loaded = true;
                    self.provider_models_error = Some(err.fix.clone());
                    self.last_error = Some(err);
                }
            }
            News::ProviderProbed { provider, result } => {
                self.provider_probes
                    .insert(provider, ProviderProbe::Answered(result));
            }
            News::ProviderProbeFailed { provider, error } => {
                self.provider_probes
                    .insert(provider, ProviderProbe::Failed(error.fix));
            }
            News::RunsLoaded(runs) => {
                self.connection.connected = true;
                self.last_error = None;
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
                        .filter(|row| row.revision > incoming.revision)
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
                if let Some(active) = self.active_run.clone() {
                    if let Some(fresh) = merged.iter().find(|r| r.id == active.id) {
                        if fresh.revision >= active.revision {
                            self.set_active_run(Some(fresh.clone()));
                        }
                    } else {
                        self.set_active_run(None);
                        if matches!(
                            self.screen,
                            ScreenId::RunMap | ScreenId::LiveSession | ScreenId::PlanReview
                        ) {
                            self.screen = ScreenId::Runs;
                        }
                    }
                }
                if self
                    .plan_review
                    .as_ref()
                    .is_some_and(|pr| !live_ids.contains(&pr.decision.run))
                {
                    self.plan_review = None;
                }
                self.draft_reviews.retain(|id, review| {
                    merged.iter().any(|run| {
                        run.id == review.decision.run
                            && run.decisions.iter().any(|d| d.open && d.id == *id)
                    })
                });
                self.runs = merged;
                effects.extend(self.refresh_changed_review());
                self.sync_selected_run_after_filter();
                effects.extend(self.preview_fetch_effects_for_selected());
            }
            News::WorkflowsLoaded(wfs) => {
                let was = self.start_workflow().map(str::to_string);
                self.start_form.selected_workflow.clone_from(&was);
                self.workflows = wfs;
                let listed = |workflows: &[WorkflowSummaryView], name: &str| {
                    workflows.iter().any(|wf| wf.name == name)
                };
                let now = if self.start_form.starting.is_some() || self.correction.is_some() {
                    was.clone()
                } else {
                    was.clone()
                        .filter(|name| listed(&self.workflows, name))
                        .or_else(|| self.workflows.first().map(|wf| wf.name.clone()))
                };
                if now != was {
                    self.move_start_form_to(now);
                }
                if let Some(name) = self
                    .start_workflow()
                    .filter(|name| listed(&self.workflows, name))
                    .map(str::to_string)
                {
                    effects.push(Effect::GetWorkflow { name: name.clone() });
                    effects.push(Effect::GetWorkflowGraph {
                        workflow: name,
                        run_id: None,
                    });
                }
                if self.screen == ScreenId::StartForm {
                    effects.extend(self.ask_if_changed());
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
                if self.start_workflow().is_none_or(|name| name == wf.name) {
                    self.start_form.workflow_detail = Some(wf);
                }
            }
            News::WorkflowGraphLoaded {
                run_id,
                graph,
                revision,
            } => {
                if let Some(rid) = run_id {
                    self.in_flight_run_graphs.remove(&rid);
                    let live_rev = self.run_revision_for(&rid);
                    let wf_name = graph.workflow.clone();
                    if let Some(snap_rev) = revision {
                        // Enforce monotonic graph revisions regardless of whether `live_rev` is
                        // cached yet, and keep at most one follow-up refresh in flight when behind.
                        if self
                            .run_graph_revisions
                            .get(&rid)
                            .is_none_or(|&prev| snap_rev >= prev)
                        {
                            self.run_graph_revisions.insert(rid.clone(), snap_rev);
                            self.run_graphs.insert(rid.clone(), graph);
                        }
                        if live_rev.is_some_and(|live| snap_rev < live) {
                            if let Some(eff) = self.request_run_graph_if_idle(&wf_name, &rid) {
                                effects.push(eff);
                            }
                        }
                    } else if !self.run_graph_revisions.contains_key(&rid) {
                        // Unverified graph response (`revision: None`): NEVER stamp `live_rev` into
                        // `run_graph_revisions` and never overwrite a verified cached graph.
                        self.run_graphs.insert(rid, graph);
                    }
                } else {
                    self.workflow_graphs.insert(graph.workflow.clone(), graph);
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
                        self.notice = Some(format!("Practice project in {}", root.display()));
                        self.upsert_run(run.clone());
                        if open {
                            self.inbox_selection = Some(self.run_row(&run).key());
                            self.detail_origin = ScreenId::Inbox;
                            if run.decisions.iter().any(|d| d.open) {
                                effects.extend(self.open_decision_for_run(&run).effects);
                            } else {
                                effects.extend(self.open_run_map(&run).effects);
                            }
                        }
                    }
                    Err(err) => self.last_error = Some(err),
                }
            }
            News::RunStarted(run) => {
                if let Some(workflow) = self.start_form.starting.take() {
                    self.start_form.runners.clear();
                    self.start_form.runner_picker = None;
                    self.start_form.request.clear();
                    self.start_form.inputs.remove(&workflow);
                }
                self.restore_start_form();
                self.upsert_run(run.clone());
                self.selected_run_id = Some(run.id.clone());
                self.set_active_run(Some(run.clone()));
                if !self.is_editor_recovery_locked() {
                    self.screen = ScreenId::RunMap;
                }
                self.selected_node = Self::focus_incident(&run);
                if let Some(eff) = self.request_run_graph_if_idle(&run.workflow, &run.id) {
                    effects.push(eff);
                }
            }
            News::RunLoaded(run) => {
                let run_id = run.id.clone();
                if !self.upsert_run(run.clone()) {
                    return effects;
                }
                if self.pending_open_run.as_ref() == Some(&run_id) {
                    self.pending_open_run = None;
                    self.set_active_run(Some(run.clone()));
                    if !self.is_editor_recovery_locked() {
                        self.screen = ScreenId::RunMap;
                    }
                    self.selected_node = Self::focus_incident(&run);
                    if let Some(eff) = self.request_run_graph_if_idle(&run.workflow, &run_id) {
                        effects.push(eff);
                    }
                } else if self.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                    self.set_active_run(Some(run.clone()));
                    self.clamp_selected_node();
                }

                let mut decision_requested = false;
                if self.pending_open_decision_run.as_ref() == Some(&run_id) {
                    self.pending_open_decision_run = None;
                    if !self.is_editor_recovery_locked() {
                        if let Some(dec) = run.decisions.iter().find(|d| d.open) {
                            self.pending_open_decision = Some(dec.id.clone());
                            effects.push(Effect::GetDecision {
                                run_id: run_id.clone(),
                                decision_id: dec.id.clone(),
                            });
                            decision_requested = true;
                        } else {
                            self.say_about_run(
                                &run_id,
                                RunWords::said("No open decision on this run."),
                            );
                        }
                    }
                }
                if !decision_requested {
                    effects.extend(self.refresh_changed_review());
                }
            }
            News::RunUpdated(run) => {
                let run_id = run.id.clone();
                let rev = run.revision;
                if self.upsert_run(run.clone()) {
                    let is_active = self.active_run.as_ref().is_some_and(|r| r.id == run_id);
                    if is_active {
                        self.set_active_run(Some(run.clone()));
                        self.clamp_selected_node();
                        if self.screen == ScreenId::RunMap {
                            match self.run_detail_tab {
                                RunDetailTab::Receipt => effects.push(Effect::GetRunReceipt {
                                    run_id: run_id.clone(),
                                }),
                                RunDetailTab::Events => effects.push(Effect::GetRunEvents {
                                    run_id: run_id.clone(),
                                }),
                                RunDetailTab::Dag | RunDetailTab::Voice => {}
                            }
                        }
                    }
                    let is_selected = self.work_tab == WorkTab::Runs
                        && self.selected_run_id.as_ref() == Some(&run_id);
                    // Keep the previous graph rendered while refreshing, and cap to one
                    // in-flight graph fetch per run so fast updates never pile up requests.
                    if (is_active || is_selected)
                        && self.run_graph_revisions.get(&run_id) != Some(&rev)
                    {
                        if let Some(eff) = self.request_run_graph_if_idle(&run.workflow, &run_id) {
                            effects.push(eff);
                        }
                    }
                    effects.extend(self.refresh_changed_review());
                }
            }
            News::RunDeleted(run_id) => {
                self.draft_reviews
                    .retain(|_, review| review.decision.run != run_id);
                self.runs.retain(|r| r.id != run_id);
                self.run_graphs.remove(&run_id);
                self.run_graph_revisions.remove(&run_id);
                self.in_flight_run_graphs.remove(&run_id);
                if self.active_run.as_ref().is_some_and(|r| r.id == run_id) {
                    self.set_active_run(None);
                    if matches!(
                        self.screen,
                        ScreenId::RunMap | ScreenId::LiveSession | ScreenId::PlanReview
                    ) {
                        self.screen = ScreenId::Runs;
                    }
                }
                if self
                    .active_receipt
                    .as_ref()
                    .is_some_and(|(rid, _)| rid == &run_id)
                {
                    self.active_receipt = None;
                }
                if self
                    .active_events
                    .as_ref()
                    .is_some_and(|(rid, _)| rid == &run_id)
                {
                    self.active_events = None;
                }
                if self
                    .plan_review
                    .as_ref()
                    .is_some_and(|pr| pr.decision.run == run_id)
                {
                    self.plan_review = None;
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
            News::RunVerified(report) => {
                if self
                    .active_run
                    .as_ref()
                    .is_some_and(|run| run.id == report.run_id)
                {
                    self.receipt_scroll = 0;
                }
                self.verifications.insert(report.run_id.clone(), report);
            }
            News::RunReceiptLoaded { run_id, receipt } => {
                self.active_receipt = Some((run_id, receipt));
            }
            News::RunEventsLoaded { run_id, events } => {
                self.active_events = Some((run_id, events));
            }
            News::DecisionLoaded {
                decision: dec,
                revision,
            } => {
                let live_run_rev = self.run_revision_for(&dec.run);
                let live = self.is_live();
                let explicitly_requested = self.pending_open_decision.as_ref() == Some(&dec.id);
                if explicitly_requested {
                    self.pending_open_decision = None;
                    self.review_origin = match self.screen {
                        ScreenId::Inbox | ScreenId::Runs => self.screen,
                        _ => ScreenId::RunMap,
                    };
                    if self
                        .plan_review
                        .as_ref()
                        .is_none_or(|current| current.decision.id != dec.id)
                    {
                        if let Some(mut current) = self.plan_review.take() {
                            current.disarm_confirm(None);
                            current.persist_active_draft_text();
                            if current.decision.open && current.has_unsent_work() {
                                self.draft_reviews
                                    .insert(current.decision.id.clone(), current);
                            }
                        }
                        self.plan_review = self
                            .draft_reviews
                            .remove(&dec.id)
                            .filter(|draft| draft.decision.run == dec.run);
                        if let Some(draft) = &mut self.plan_review {
                            draft.on_resize(self.viewport.0, self.viewport.1);
                            draft.review_rev_verified = false;
                        }
                    }
                }
                // Never let an unsolicited decision for a different decision clobber active
                // PlanReview (and its draft), and never yank the operator onto PlanReview
                // unless explicitly requested.
                if let Some(existing) = &mut self.plan_review {
                    if self.screen == ScreenId::PlanReview
                        && !explicitly_requested
                        && existing.decision.id != dec.id
                    {
                        return effects;
                    }
                    if existing.decision.id == dec.id {
                        effects.extend(existing.read_landed(live));
                        match revision {
                            Some(snap_rev) => {
                                self.decision_rev_retry_count = 0;
                                self.decision_rev_retry_target = None;
                                if existing.review_rev > 0 && snap_rev < existing.review_rev {
                                    // Out-of-order older reply: ignore even while unverified so a
                                    // late stale snapshot can never roll back `review_rev`.
                                    effects.extend(existing.ask_read(live));
                                    return effects;
                                }
                                let stale_against_live =
                                    live_run_rev.is_some_and(|latest| latest > snap_rev);
                                existing.refresh_preserving_draft(dec.clone(), snap_rev);
                                if stale_against_live {
                                    existing.review_rev_verified = false;
                                    existing.disarm_confirm(Some(format_plan_review_message(
                                        PlanReviewMessage::ReviewSnapshotLagsLive,
                                    )));
                                    effects.extend(existing.ask_read(live));
                                }
                            }
                            None => {
                                // Fail closed: never substitute live_run_rev for an unverified snapshot.
                                if self.decision_rev_retry_target.as_ref() != Some(&dec.id) {
                                    self.decision_rev_retry_target = Some(dec.id.clone());
                                    self.decision_rev_retry_count = 0;
                                }
                                existing.review_rev_verified = false;
                                if self.decision_rev_retry_count < MAX_UNVERIFIED_DECISION_RETRIES {
                                    self.decision_rev_retry_count =
                                        self.decision_rev_retry_count.saturating_add(1);
                                    existing.disarm_confirm(Some(format_plan_review_message(
                                        PlanReviewMessage::ReviewUnverifiedRevision,
                                    )));
                                    effects.extend(existing.ask_read(live));
                                } else {
                                    existing.disarm_confirm(Some(format_plan_review_message(
                                        PlanReviewMessage::ReviewUnverifiedPressRefresh,
                                    )));
                                }
                            }
                        }
                        if explicitly_requested && !self.is_editor_recovery_locked() {
                            self.screen = ScreenId::PlanReview;
                        }
                        return effects;
                    }
                }
                if !explicitly_requested && self.screen != ScreenId::PlanReview {
                    return effects;
                }
                if self.is_editor_recovery_locked() {
                    return effects;
                }
                if self.active_run.is_none() {
                    if let Some(found) = self.runs.iter().find(|r| r.id == dec.run).cloned() {
                        self.set_active_run(Some(found));
                    }
                }
                let dec_id = dec.id.clone();
                match revision {
                    Some(snap_rev) => {
                        self.decision_rev_retry_count = 0;
                        self.decision_rev_retry_target = None;
                        let stale_against_live = live_run_rev.is_some_and(|live| live > snap_rev);
                        let mut state = PlanReviewState::new(dec, snap_rev, self.viewport);
                        state.review_rev_verified = !stale_against_live;
                        if self.can(Method::DecisionMarkOpened)
                            && state.decision.open
                            && self.can_answer(&state.decision)
                        {
                            effects.push(state.mark_active_place_effect());
                        }
                        if stale_against_live {
                            effects.extend(state.ask_read(live));
                        }
                        self.plan_review = Some(state);
                        self.screen = ScreenId::PlanReview;
                    }
                    None => {
                        // Fail closed: keep confirmation blocked until a verified revision lands.
                        if self.decision_rev_retry_target.as_ref() != Some(&dec_id) {
                            self.decision_rev_retry_target = Some(dec_id.clone());
                            self.decision_rev_retry_count = 0;
                        }
                        let mut state = PlanReviewState::new_unverified(dec, self.viewport);
                        if self.can(Method::DecisionMarkOpened)
                            && state.decision.open
                            && self.can_answer(&state.decision)
                        {
                            effects.push(state.mark_active_place_effect());
                        }
                        if self.decision_rev_retry_count < MAX_UNVERIFIED_DECISION_RETRIES {
                            self.decision_rev_retry_count =
                                self.decision_rev_retry_count.saturating_add(1);
                            effects.extend(state.ask_read(live));
                        } else {
                            state.validation_error = Some(format_plan_review_message(
                                PlanReviewMessage::ReviewUnverifiedPressRefresh,
                            ));
                        }
                        self.plan_review = Some(state);
                        self.screen = ScreenId::PlanReview;
                    }
                }
            }
            News::NoteSaved {
                decision: dec,
                revision,
                submission_id,
            } => {
                let run_id = dec.run.clone();
                if let Some(draft) = self.draft_reviews.get_mut(&dec.id) {
                    draft.reconcile_note_submission(submission_id);
                }
                let live_run_rev = self.run_revision_for(&run_id);
                let live = self.is_live();
                effects.push(Effect::GetRun {
                    run_id: run_id.clone(),
                });
                if let Some(pr) = &mut self.plan_review {
                    if pr.decision.id == dec.id {
                        match revision {
                            Some(snap_rev) => {
                                self.decision_rev_retry_count = 0;
                                self.decision_rev_retry_target = None;
                                if pr.review_rev > 0 && snap_rev < pr.review_rev {
                                    // Late older NoteSaved reply: reconcile draft only, never roll
                                    // the displayed decision or `review_rev` backward (even when unverified).
                                    pr.reconcile_note_submission(submission_id);
                                    if pr.confirm.is_some() {
                                        pr.disarm_confirm(Some(format_plan_review_message(
                                            PlanReviewMessage::ReviewChangedDisarmed,
                                        )));
                                    }
                                    self.notice = Some(format_plan_review_message(
                                        PlanReviewMessage::NoteSaved,
                                    ));
                                    effects.extend(pr.ask_read(live));
                                    return effects;
                                }
                                pr.apply_note_saved(dec.clone(), snap_rev, submission_id);
                                self.notice =
                                    Some(format_plan_review_message(PlanReviewMessage::NoteSaved));
                                if live_run_rev.is_some_and(|latest| latest > snap_rev) {
                                    effects.extend(pr.ask_read(live));
                                }
                            }
                            None => {
                                // Fail closed: never substitute active `pr.review_rev` for `None`.
                                if self.decision_rev_retry_target.as_ref() != Some(&dec.id) {
                                    self.decision_rev_retry_target = Some(dec.id.clone());
                                    self.decision_rev_retry_count = 0;
                                }
                                pr.reconcile_note_submission(submission_id);
                                pr.review_rev_verified = false;
                                self.notice =
                                    Some(format_plan_review_message(PlanReviewMessage::NoteSaved));
                                if self.decision_rev_retry_count < MAX_UNVERIFIED_DECISION_RETRIES {
                                    self.decision_rev_retry_count =
                                        self.decision_rev_retry_count.saturating_add(1);
                                    pr.disarm_confirm(Some(format_plan_review_message(
                                        PlanReviewMessage::ReviewUnverifiedRevision,
                                    )));
                                    effects.extend(pr.ask_read(live));
                                } else {
                                    pr.disarm_confirm(Some(format_plan_review_message(
                                        PlanReviewMessage::ReviewUnverifiedPressRefresh,
                                    )));
                                }
                            }
                        }
                        return effects;
                    }
                }
                // Late NoteSaved for a decision that is no longer active must NEVER replace
                // the currently open PlanReview or its draft composer.
                self.notice = Some("Note saved.".to_string());
            }
            News::DecisionResolved {
                decision_id,
                resolved,
            } => {
                let applied = applied_lines(&resolved);
                let run = resolved.run;
                let run_id = run.id.clone();
                self.draft_reviews.remove(&decision_id);
                let same_run = self
                    .active_run
                    .as_ref()
                    .is_none_or(|current| current.id == run.id);
                let answered = same_run
                    && self.plan_review.as_ref().is_some_and(|review| {
                        review.decision.run == run.id && review.decision.id == decision_id
                    })
                    && !run.decisions.iter().any(|d| d.id == decision_id && d.open);

                // A push can overtake the reply. Its newer snapshot and this
                // acknowledgement of the submitted decision are both valid.
                if self
                    .run_revision_for(&run.id)
                    .is_none_or(|rev| rev <= run.revision)
                    && self.upsert_run(run.clone())
                    && same_run
                {
                    self.set_active_run(Some(run));
                }
                if answered {
                    self.plan_review = None;
                    if self.screen == ScreenId::PlanReview && !self.is_editor_recovery_locked() {
                        self.screen = ScreenId::RunMap;
                        self.last_error = None;
                        let words = if applied.is_empty() {
                            RunWords::said("Decision recorded.")
                        } else {
                            RunWords::Said(applied)
                        };
                        self.say_about_run(&run_id, words);
                    }
                }
            }
            News::DecisionReadFailed { decision_id, error } => {
                let live = self.is_live();
                if let Some(review) = self
                    .plan_review
                    .as_mut()
                    .filter(|review| review.decision.id == decision_id)
                {
                    effects.extend(review.read_failed(live));
                }
                self.last_error = Some(error);
            }
            News::DecisionResolveFailed {
                run_id,
                decision_id,
                error,
            } => {
                let live = self.is_live();
                let on_review = self.screen == ScreenId::PlanReview;
                match &mut self.plan_review {
                    Some(review) if review.decision.id == decision_id => {
                        // What the decision offers may have changed since it was read: the
                        // refusal reads it again, and the fresh view keeps the confirmation
                        // only while it still offers the option.
                        review.refuse_in_flight(error.fix.clone());
                        effects.extend(review.ask_read(live));
                        if !on_review {
                            self.say_about_run(&run_id, RunWords::Refused(error));
                        }
                    }
                    Some(_) | None => self.say_about_run(&run_id, RunWords::Refused(error)),
                }
            }
            News::RunRefused { run_id, error } => {
                self.say_about_run(&run_id, RunWords::Refused(error));
            }
            News::RunGranted(granted) => {
                let run_id = granted.run.id.clone();
                effects.extend(self.apply_news(News::RunUpdated(granted.run)));
                self.say_about_run(&run_id, RunWords::said(granted.granted));
            }
            News::DecisionPlaceMarked => {}
            News::DecisionRequested {
                run_id,
                revision,
                mut decisions,
            } => {
                self.connection.last_revision = self.connection.last_revision.max(revision);
                if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
                    if revision >= run.revision {
                        crate::inbox::carry_permissions(&run.decisions, &mut decisions);
                        run.decisions = decisions.clone();
                        run.revision = revision;
                    }
                }
                if let Some(active) = self.active_run.as_mut() {
                    if active.id == run_id && revision >= active.revision {
                        active.decisions = decisions.clone();
                        active.revision = revision;
                    }
                }
                effects.extend(self.refresh_changed_review());
            }
            News::VoiceReceived(msg) => {
                if self.active_run.as_ref().is_some_and(|r| r.id == msg.run_id)
                    && !self
                        .voice
                        .iter()
                        .any(|m| m.session_id == msg.session_id && m.seq == msg.seq)
                {
                    let cursor = msg.cursor();
                    if let Some(first) = self
                        .voice
                        .iter_mut()
                        .find(|m| cursor.same_call(&m.cursor()))
                    {
                        if first.seq >= msg.seq {
                            return effects;
                        }
                        *first = msg;
                    } else {
                        if self.voice.len() >= MAX_VOICE_LINES {
                            self.voice.pop_front();
                        }
                        self.voice.push_back(msg);
                    }
                    if !self.voice_tailing {
                        self.voice_unread_below = self.voice_unread_below.saturating_add(1);
                    }
                }
            }
            News::SessionSteered(run_id) => {
                self.say_about_run(&run_id, RunWords::said("Steering message queued."));
            }
            News::SessionInterrupted(run_id) => {
                self.say_about_run(
                    &run_id,
                    RunWords::said("Yunta accepted the interrupt. Check the agent status."),
                );
            }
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
                        self.last_error = None;
                    }
                    let busy_input = self.is_typing_mode()
                        || self.start_form.typing()
                        || self.lifecycle_confirm.is_some()
                        || self.palette.open
                        || self.show_help
                        || self.screen == ScreenId::EditorDiagnostics;
                    if busy_input {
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
                        self.last_error = None;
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
                }
            }
            News::ProvidersLoaded(providers) => {
                self.providers = providers;
                let total = self.provider_ids().len();
                if total == 0 {
                    self.selected_provider = 0;
                } else {
                    self.selected_provider = self.selected_provider.min(total - 1);
                }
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
            News::SettingsPreviewed {
                scope,
                generation,
                result,
            } => {
                let cfg = self.config_state_mut(scope);
                if cfg.fields.generation == generation {
                    match result {
                        Ok(preview) if preview.source == cfg.source => cfg.fields.resolve(preview),
                        Err(err) => cfg.fields.preview_error = Some(err.fix),
                        _ => {}
                    }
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
                    effects.extend(cfg.rebuild_fields(target_scope));
                }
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
                if target_scope == SettingsScope::Project
                    && revision.is_none()
                    && self.is_admin()
                    && self.init_preview.is_none()
                    && !self.init_preview_loading
                {
                    self.init_preview_loading = true;
                    effects.push(Effect::PreviewProjectInit);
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
                let summary = serde_json::to_string_pretty(&policy_status)
                    .unwrap_or_else(|_| format!("active: {}", policy_status.active));
                self.org_config.loaded = true;
                self.org_config.dirty = false;
                self.org_config.revision = policy_status.key_id.clone();
                self.org_config.source = summary;
            }
            News::ConfigSaved {
                scope,
                saved_source,
            } => {
                self.last_error = None;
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
                self.last_error = Some(ProtocolError::new(
                    yunta_protocol::error::ErrorCode::Conflict,
                    Some("revision_conflict"),
                    message.clone(),
                ));
                let can_replace = self.editor_recovery.as_ref().is_none_or(
                    |r| matches!(r.target, EditorTarget::Config { scope: s } if s == scope),
                );
                if !can_replace {
                    self.notice = Some(format!(
                        "Save conflict (409) on {} config; active recovery buffer preserved.",
                        scope.as_str()
                    ));
                } else {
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
                            "Save conflict (409) on {} config: {message}",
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
                self.last_error = None;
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
                effects.push(Effect::GetWorkflow {
                    name: saved.name.clone(),
                });
                effects.push(Effect::GetWorkflowGraph {
                    workflow: saved.name,
                    run_id: None,
                });
            }
            News::WorkflowSaveConflict { name, message } => {
                if self.saving_workflow.as_deref() == Some(name.as_str()) {
                    self.saving_workflow = None;
                }
                self.last_error = Some(ProtocolError::new(
                    yunta_protocol::error::ErrorCode::Conflict,
                    Some("revision_conflict"),
                    message.clone(),
                ));
                let can_replace = self.editor_recovery.as_ref().is_none_or(
                    |r| matches!(&r.target, EditorTarget::Workflow { name: n, .. } if n == &name),
                );
                if !can_replace {
                    self.notice = Some(format!(
                        "Save conflict (409) on {name}.yaml; active recovery buffer preserved."
                    ));
                } else {
                    let (place, source, expected_revision) = self
                        .editor_recovery
                        .as_ref()
                        .filter(|r| {
                            matches!(&r.target, EditorTarget::Workflow { name: n, .. } if n == &name)
                        })
                        .map(|r| {
                            let p = match &r.target {
                                EditorTarget::Workflow { place, .. } => place.clone(),
                                EditorTarget::Config { .. } => {
                                    yunta_protocol::views::WorkflowPlace::Project
                                }
                            };
                            (p, r.source.clone(), r.expected_revision.clone())
                        })
                        .unwrap_or_else(|| {
                            let wf = self.start_form.workflow_detail.as_ref();
                            (
                                wf.map_or(yunta_protocol::views::WorkflowPlace::Project, |w| {
                                    w.place.clone()
                                }),
                                wf.map(|w| w.source.clone()).unwrap_or_default(),
                                wf.map(|w| w.revision.clone()),
                            )
                        });
                    self.editor_recovery = Some(EditorRecoveryState {
                        target: EditorTarget::Workflow {
                            name: name.clone(),
                            place,
                        },
                        label: format!("{name}.yaml"),
                        source,
                        expected_revision,
                        diagnostics: Vec::new(),
                        editor_error: None,
                        conflict_notice: Some(format!(
                            "Save conflict (409) on {name}.yaml: {message}"
                        )),
                        ready_to_save: false,
                        confirm_discard: false,
                        scroll: 0,
                    });
                    self.palette.open = false;
                    self.screen = ScreenId::EditorDiagnostics;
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
                    if let Some(pr) = &mut self.plan_review {
                        pr.review_rev_verified = false;
                        let reason = if !connected {
                            format_plan_review_message(
                                PlanReviewMessage::DaemonDisconnectedDisarmed,
                            )
                        } else {
                            format_plan_review_message(PlanReviewMessage::ResyncingDisarmed)
                        };
                        pr.disarm_confirm(Some(reason));
                    }
                } else if (was_resyncing || !was_connected) && !self.is_in_maintenance() {
                    effects.extend(self.refresh_effects_for_active_screen());
                    if let Some(pr) = &mut self.plan_review {
                        effects.extend(pr.caught_up(true));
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
                self.last_error = Some(error.clone());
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
                        recovery.editor_error =
                            Some(format!("Save failed for {label}: {}", error.fix));
                        if recovery.conflict_notice.is_none() {
                            recovery.ready_to_save = true;
                        }
                        self.palette.open = false;
                        self.screen = ScreenId::EditorDiagnostics;
                    }
                }
            }
            News::Error(err) => {
                self.pending_workflow_edit = None;
                self.pending_config_edit = None;
                self.in_flight_run_graphs.clear();
                if err.rule.as_deref() == Some("decode_response") {
                    self.start_form.preflight_loading = false;
                    self.migrations.loading = false;
                    self.migrations.applying = false;
                    self.init_preview_loading = false;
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
                    self.last_error = Some(err);
                }
            }
        }
        effects
    }

    fn refresh_changed_review(&mut self) -> Option<Effect> {
        let review = self.plan_review.as_mut()?;
        let run = self.runs.iter().find(|r| r.id == review.decision.run)?;
        let current = run.decisions.iter().find(|d| d.id == review.decision.id);
        let open = current.is_some_and(|d| d.open);
        if current.is_some_and(|d| d.can_resolve == Some(false)) && review.confirm.is_some() {
            review.disarm_confirm(Some("Access changed. This decision is read only.".into()));
        }
        if open && run.revision <= review.review_rev {
            return None;
        }
        review.review_rev_verified = false;
        if review.confirm.is_some() {
            let message = if open {
                PlanReviewMessage::ReviewChangedDisarmed
            } else {
                PlanReviewMessage::GateResolvedExternally
            };
            review.disarm_confirm(Some(format_plan_review_message(message)));
        }
        Some(Effect::GetDecision {
            run_id: run.id.clone(),
            decision_id: review.decision.id.clone(),
        })
    }

    /// Upserts `run` respecting monotonic revision order; returns `false` and
    /// records a stale-revision notice if an older revision arrives.
    fn upsert_run(&mut self, mut run: RunView) -> bool {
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
            crate::inbox::carry_permissions(&slot.decisions, &mut run.decisions);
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
                run_id: Some(run_id.clone()),
            })
        } else {
            None
        }
    }

    fn preview_fetch_effects_for_selected(&mut self) -> Vec<Effect> {
        if self.work_tab != WorkTab::Runs {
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

    fn open_selected_run_map(&mut self) -> UpdateOutcome {
        let Some(run) = self.selected_run().cloned() else {
            return UpdateOutcome::handled(Vec::new());
        };
        self.open_run_map(&run)
    }

    fn open_run_map(&mut self, run: &RunView) -> UpdateOutcome {
        self.detail_origin = if self.screen == ScreenId::Inbox {
            ScreenId::Inbox
        } else {
            ScreenId::Runs
        };
        self.set_active_run(Some(run.clone()));
        self.pending_open_run = Some(run.id.clone());
        self.screen = ScreenId::RunMap;
        self.run_detail_tab = RunDetailTab::Dag;
        self.selected_node = Self::focus_incident(run);
        let mut effects = vec![Effect::GetRun {
            run_id: run.id.clone(),
        }];
        if let Some(eff) = self.request_run_graph_if_idle(&run.workflow, &run.id) {
            effects.push(eff);
        }
        UpdateOutcome::handled(effects)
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
            ScreenId::Providers => vec![Effect::GetProviderStatus, Effect::GetProviderModels],
            ScreenId::Daemon | ScreenId::Migrations => {
                vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan]
            }
            ScreenId::Settings => vec![
                self.fetch_effect_for_settings_scope(self.settings_scope),
                Effect::LoadMigrationPlan,
            ],
            ScreenId::RunMap => {
                if let Some(run) = self.active_run.clone() {
                    let mut effs = self.fetch_effects_for_run_detail_tab(&run);
                    if let Some(graph_eff) = self.request_run_graph_if_idle(&run.workflow, &run.id)
                    {
                        if !effs.contains(&graph_eff) {
                            effs.push(graph_eff);
                        }
                    }
                    effs
                } else {
                    Vec::new()
                }
            }
            ScreenId::StartForm => std::iter::once(Effect::ListWorkflows)
                .chain(self.trigger_start_preflight())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn open_decision_for_run(&mut self, run: &RunView) -> UpdateOutcome {
        if self.screen == ScreenId::Runs {
            self.detail_origin = ScreenId::Runs;
        }
        if let Some(open_dec) = self.run_row(run).decision {
            self.set_active_run(Some(run.clone()));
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

    fn workspace_refresh_effects(&self) -> Vec<Effect> {
        vec![
            Effect::ListRuns { all: true },
            Effect::ListWorkflows,
            Effect::GetProviderStatus,
            Effect::GetProviderModels,
            Effect::GetMergeQueueStatus,
            Effect::ListInitiatives,
        ]
    }

    /// The workflow the start form is on: the one selected, else the first listed.
    pub(crate) fn start_workflow(&self) -> Option<&str> {
        self.start_form
            .selected_workflow
            .as_deref()
            .or_else(|| self.workflows.first().map(|wf| wf.name.as_str()))
    }

    /// Puts the start form on `workflow`. The text being typed stays with the workflow the form
    /// leaves, and what belongs to that workflow alone (its source, gate answers and report)
    /// goes.
    fn move_start_form_to(&mut self, workflow: Option<String>) {
        self.keep_start_edit();
        self.start_form.runners.clear();
        self.start_form.runner_picker = None;
        self.start_form.selected_workflow = workflow;
        self.start_form.workflow_detail = None;
        self.start_form.selected_gates.clear();
        self.start_form.focus = Some(StartField::Workflow);
        self.start_form.follow_focus = true;
        self.start_form.preflight = None;
        self.start_form.preflight_error = None;
        self.start_form.start_error = None;
    }

    fn form_request(&self) -> RunRequest {
        let mut run = self
            .start_form
            .request_for(self.start_workflow().unwrap_or_default());
        if let Some(correction) = &self.correction {
            run.project.clone_from(&correction.project);
            run.workspace.clone_from(&correction.workspace);
        }
        run
    }

    /// Asks `run.preflight` in readiness mode with what the form holds, unless a `run.start` is
    /// in flight: the form then holds still, and its answer is the next report.
    fn trigger_start_preflight(&mut self) -> Option<Effect> {
        if self.start_form.starting.is_some() {
            return None;
        }
        let run = self.form_request();
        self.start_form.preflight_seq = self.start_form.preflight_seq.wrapping_add(1);
        self.start_form.runner_picker = None;
        self.start_form.preflight_loading = true;
        self.start_form.preflight_error = None;
        self.start_form.asked = Some(run.clone());
        Some(Effect::RunPreflight {
            request_id: self.start_form.preflight_seq,
            run,
        })
    }

    /// Asks again when what the form holds differs from what the last `run.preflight` carried:
    /// a person committed a field, or a list read again moved the form to another workflow, so
    /// a keystroke alone never asks. Maintenance Mode asks nothing, as opening the form there
    /// does not.
    fn ask_if_changed(&mut self) -> Vec<Effect> {
        if self.is_in_maintenance() || self.start_form.asked.as_ref() == Some(&self.form_request())
        {
            return Vec::new();
        }
        self.trigger_start_preflight().into_iter().collect()
    }

    /// Whether Enter starts a run: nothing is in flight, and the last report, which answers what
    /// the form holds now, has no issue.
    #[must_use]
    pub fn start_offered(&self) -> bool {
        let form = &self.start_form;
        !self.is_in_maintenance()
            && !form.typing()
            && form.runner_picker.is_none()
            && !form.preflight_loading
            && form.starting.is_none()
            && form.preflight_error.is_none()
            && self.start_workflow().is_some()
            && form.preflight.as_ref().is_some_and(PreflightReport::ok)
            && form.asked.as_ref() == Some(&self.form_request())
    }

    /// Takes `report` as the form's report, a preflight's or a refused start's: each issue then
    /// paints where it belongs. The cursor stays where the person is; only a refused start
    /// moves it, to the first field the refusal names.
    fn take_start_report(&mut self, report: PreflightReport) -> Vec<Effect> {
        let mut effects = Vec::new();
        let needs_init = report.issues.iter().any(|i| {
            matches!(i.kind, PreflightIssueKind::ProjectNotInitialized)
                || matches!(i.remediation, Some(RemediationAction::InitProject))
        });
        self.start_form.preflight = Some(report);
        if let Some(StartField::Input(focused)) = self.start_form.focus.clone() {
            let workflow = self.start_workflow().unwrap_or_default();
            if !self
                .start_form
                .custom_inputs(workflow)
                .iter()
                .any(|inp| inp.name == focused)
            {
                self.keep_start_edit();
                self.start_form.focus = Some(StartField::Workflow);
            }
        }
        if needs_init
            && self.is_admin()
            && self.init_preview.is_none()
            && !self.init_preview_loading
        {
            self.init_preview_loading = true;
            effects.push(Effect::PreviewProjectInit);
        }
        effects
    }

    fn focus_first_issue_field(&mut self) {
        let workflow = self.start_workflow().unwrap_or_default();
        if let Some(field) = self.start_form.first_issue_field(workflow) {
            self.start_form.focus = Some(field);
            self.start_form.follow_focus = true;
        }
    }

    /// Enter on the start form: starts the run when [`Self::start_offered`], and otherwise says
    /// in one line why it does not.
    fn press_start(&mut self) -> UpdateOutcome {
        let withheld = |app: &mut Self, why: String| {
            app.notice = Some(why);
            UpdateOutcome::handled(Vec::new())
        };
        if self.is_in_maintenance() {
            return withheld(
                self,
                "Daemon is in Maintenance Mode. Press M to open Migrations.".to_string(),
            );
        }
        if self.start_form.preflight_loading {
            return withheld(
                self,
                "Checking workflow readiness; wait for preflight to finish.".to_string(),
            );
        }
        if let Some(err) = &self.start_form.preflight_error {
            let hint = if err.rule.as_deref() == Some("migration_required") {
                "Migration required. Press M to open Migrations.".to_string()
            } else {
                format!("Preflight failed: {}. Press r to retry.", err.fix)
            };
            return withheld(self, hint);
        }
        if self.start_workflow().is_none() {
            return withheld(self, "No workflow available to start.".to_string());
        }
        let run = self.form_request();
        let answered = self.start_form.asked.as_ref() == Some(&run);
        let Some(report) = self.start_form.preflight.as_ref().filter(|_| answered) else {
            self.notice = Some("Running preflight readiness check...".to_string());
            return UpdateOutcome::handled(self.trigger_start_preflight().into_iter().collect());
        };
        if let Some(leading) = report.leading_issue() {
            let hint = self.start_form_blocked_hint(leading);
            self.start_form.scroll = 0;
            self.start_form.follow_focus = false;
            self.focus_first_issue_field();
            return withheld(self, hint);
        }
        if let Some(correction) = &self.correction {
            if !self.can(Method::RunStart)
                || !self.connection.connected
                || self.connection.resyncing
                || correction.workflow != run.workflow
                || report.workflow != run.workflow
                || !self.runs.iter().any(|previous| {
                    previous.id == correction.source && previous.status == RunStatus::Stopped
                })
            {
                return withheld(
                    self,
                    "Correction unavailable. Refresh the stopped run and check access.".into(),
                );
            }
        }
        self.start_form.start_error = None;
        self.start_form.starting = Some(run.workflow.clone());
        UpdateOutcome::handled(vec![Effect::StartRun {
            run,
            corrects: self.correction_source().cloned(),
        }])
    }

    fn start_input(&self, workflow: &str, name: &str) -> Option<&WorkflowInputView> {
        self.start_form
            .custom_inputs(workflow)
            .into_iter()
            .find(|inp| inp.name == name)
    }

    /// Whether the start form's input `name` is a choice: a `bool`, or an `enum` with values.
    fn is_choice_input(&self, name: &str) -> bool {
        self.start_input(self.start_workflow().unwrap_or_default(), name)
            .is_some_and(|inp| !choice_values(inp).is_empty())
    }

    /// Starts typing into the focused text field, from the text it shows; a choice input takes
    /// no text.
    fn begin_start_edit(&mut self) {
        let workflow = self.start_workflow().unwrap_or_default().to_string();
        let text = match self.start_form.active_field() {
            StartField::Input(name) => {
                if self.is_choice_input(&name) {
                    return;
                }
                self.shown_start_input(&workflow, &name).to_string()
            }
            _ => {
                self.start_form.focus = Some(StartField::Request);
                self.start_form.request.clone()
            }
        };
        self.start_form.editing = Some(TextEditBuffer::from_text(text));
        self.start_form.follow_focus = true;
    }

    fn shown_start_input(&self, workflow: &str, name: &str) -> &str {
        self.start_input(workflow, name)
            .and_then(|inp| self.start_form.shown(workflow, inp))
            .unwrap_or_default()
    }

    /// Ends typing and keeps the text: the request text trimmed, and an input's text as
    /// [`WorkflowInputView::held`] decides.
    fn keep_start_edit(&mut self) {
        let Some(edit) = self.start_form.editing.take() else {
            return;
        };
        let workflow = self.start_workflow().unwrap_or_default().to_string();
        match self.start_form.active_field() {
            StartField::Request => self.start_form.request = edit.as_str().trim().to_string(),
            StartField::Input(name) => {
                if let Some(input) = self.start_input(&workflow, &name).cloned() {
                    self.start_form.hold(&workflow, &input, edit.as_str());
                }
            }
            StartField::Workflow | StartField::Gate(_) => {}
        }
    }

    /// The person leaves the field they typed into: keeps its text and asks when what the form
    /// holds changed.
    fn commit_start_edit(&mut self) -> Vec<Effect> {
        self.keep_start_edit();
        self.ask_if_changed()
    }

    /// The person picks a value of the choice input `name`; picking one asks when what the form
    /// holds changed.
    fn choose_start_input(&mut self, name: &str, step: ChoiceMove) -> Vec<Effect> {
        let workflow = self.start_workflow().unwrap_or_default().to_string();
        let Some(inp) = self.start_input(&workflow, name).cloned() else {
            return Vec::new();
        };
        let values = choice_values(&inp);
        let Some(last) = values.len().checked_sub(1) else {
            return Vec::new();
        };
        let at = self
            .start_form
            .shown(&workflow, &inp)
            .and_then(|shown| values.iter().position(|v| v == shown));
        let next = match (step, at) {
            (ChoiceMove::Left, Some(i)) => i.saturating_sub(1),
            (ChoiceMove::Right, Some(i)) => (i + 1).min(last),
            (ChoiceMove::Next, Some(i)) => (i + 1) % values.len(),
            (ChoiceMove::Left | ChoiceMove::Next, None) => 0,
            (ChoiceMove::Right, None) => last,
        };
        self.start_form.follow_focus = true;
        if at == Some(next) {
            return Vec::new();
        }
        let Some(value) = values.get(next) else {
            return Vec::new();
        };
        self.start_form.hold(&workflow, &inp, value);
        self.ask_if_changed()
    }

    /// The person picks an answer of the gate at `gate_idx`; picking one asks when what the form
    /// holds changed.
    fn choose_start_gate(&mut self, gate_idx: usize, forward: bool) -> Vec<Effect> {
        self.start_form.cycle_gate(gate_idx, forward);
        self.start_form.follow_focus = true;
        self.ask_if_changed()
    }

    /// The one line Enter says for a report that `leading` blocks.
    fn start_form_blocked_hint(&self, leading: &PreflightIssue) -> String {
        if matches!(leading.kind, PreflightIssueKind::PolicyDenied { .. }) {
            return format!("{}: {}", leading.message, leading.fix);
        }
        let rems = self.start_form_remediations();
        if rems
            .iter()
            .any(|r| matches!(r, RemediationAction::InitProject))
        {
            return if self.is_admin() {
                "Project not initialized. Press I to initialize project config.".to_string()
            } else {
                "Project not initialized. Ask a project Admin to initialize .yunta/config.yaml (C view settings)."
                    .to_string()
            };
        }
        if rems
            .iter()
            .any(|r| matches!(r, RemediationAction::RunMigrate))
        {
            return "Storage migration required. Press M to open Migrations.".to_string();
        }
        if rems
            .iter()
            .any(|r| matches!(r, RemediationAction::EditConfig { .. }))
        {
            return "Configuration is invalid. Press C to open Settings.".to_string();
        }
        if rems
            .iter()
            .any(|r| matches!(r, RemediationAction::CheckProviders))
        {
            return "No agent providers available. Press P to inspect Providers.".to_string();
        }
        format!("{}: {}", leading.message, leading.fix)
    }

    fn arm_project_init_confirm(&mut self) -> UpdateOutcome {
        if !self.is_admin() {
            self.notice = Some("Ask a project Admin to initialize .yunta/config.yaml.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        if self.init_applying {
            self.notice = Some("Project initialization is already in progress.".to_string());
            return UpdateOutcome::handled(Vec::new());
        }
        let consequence = if let Some(preview) = &self.init_preview {
            let providers = if preview.detected_providers.is_empty() {
                preview.primary_provider.clone()
            } else {
                preview.detected_providers.join(", ")
            };
            format!(
                "Writes starter .yunta/config.yaml (providers: {providers}; test: {}). Enter confirms, Esc cancels.",
                preview.test_command
            )
        } else {
            "Writes starter .yunta/config.yaml using detected local providers and test command. Enter confirms, Esc cancels."
                .to_string()
        };
        self.lifecycle_confirm = Some(LifecycleConfirm {
            title: "Initialize project config".to_string(),
            consequence,
            effect: Effect::InitProject { force: false },
        });
        UpdateOutcome::handled(Vec::new())
    }

    fn open_settings_scope(&mut self, scope: SettingsScope) -> UpdateOutcome {
        self.settings_scope = scope;
        self.settings_scroll = 0;
        self.navigate_to_settings();
        let mut effects = vec![
            self.fetch_effect_for_settings_scope(scope),
            Effect::LoadMigrationPlan,
        ];
        if scope == SettingsScope::Project
            && self.project_config.loaded
            && self.project_config.revision.is_none()
            && self.is_admin()
            && self.init_preview.is_none()
            && !self.init_preview_loading
        {
            self.init_preview_loading = true;
            effects.push(Effect::PreviewProjectInit);
        }
        UpdateOutcome::handled(effects)
    }

    fn confirm_run_control(&mut self, run: RunView, stop: bool) -> UpdateOutcome {
        let (action, detail, effect) = match (stop, run.status) {
            (true, RunStatus::Running | RunStatus::Waiting) => (
                "Stop",
                "End this attempt and keep its history.",
                Effect::StopRun {
                    run_id: run.id.clone(),
                },
            ),
            (false, RunStatus::Stopped) => (
                "Resume",
                "Continue this run on the same base.",
                Effect::ResumeRun {
                    run_id: run.id.clone(),
                    runner: self.runner_override.clone(),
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

    pub(crate) fn correction_source(&self) -> Option<&RunId> {
        self.correction.as_ref().map(|start| &start.source)
    }

    fn restore_start_form(&mut self) -> bool {
        let Some(correction) = self.correction.take() else {
            return false;
        };
        let sequence = self.start_form.preflight_seq;
        self.start_form = correction.previous_form;
        self.start_form.preflight_seq = sequence.wrapping_add(1);
        true
    }

    fn start_correction(&mut self, run: &RunView) -> UpdateOutcome {
        if run.status != RunStatus::Stopped
            || self.start_form.starting.is_some()
            || !self.can(Method::RunStart)
            || !self.connection.connected
            || self.connection.resyncing
        {
            self.notice =
                Some("Select a stopped run and check your access before correcting it.".into());
            return UpdateOutcome::handled(Vec::new());
        }
        if !self.workflows.iter().any(|wf| wf.name == run.workflow) {
            self.notice = Some("Open this run's project to start the same workflow.".into());
            return UpdateOutcome::handled(vec![Effect::ListWorkflows]);
        }
        self.restore_start_form();
        let previous_form = std::mem::take(&mut self.start_form);
        self.start_form.preflight_seq = previous_form.preflight_seq;
        self.start_form.selected_workflow = Some(run.workflow.clone());
        self.start_form.request = run.request.clone().unwrap_or_default();
        self.correction = Some(Correction {
            source: run.id.clone(),
            workflow: run.workflow.clone(),
            project: run.project.clone(),
            workspace: run.target.as_ref().and_then(|t| t.workspace.clone()),
            previous_form,
        });
        self.prepare_start_form()
    }

    /// Opens the start form, which asks again; a form left while its `run.start` is in flight
    /// opens as it was left, still held.
    fn open_start_form(&mut self) -> UpdateOutcome {
        self.detail_origin = if self.screen == ScreenId::Inbox {
            ScreenId::Inbox
        } else {
            ScreenId::Runs
        };
        self.restore_start_form();
        if self.start_form.starting.is_none() {
            self.start_form.runners.clear();
            self.start_form.runner_picker = None;
        }
        self.prepare_start_form()
    }

    fn prepare_start_form(&mut self) -> UpdateOutcome {
        self.screen = ScreenId::StartForm;
        if self.start_form.starting.is_some() {
            return UpdateOutcome::handled(Vec::new());
        }
        self.start_form.focus = Some(StartField::Workflow);
        self.start_form.editing = None;
        self.start_form.scroll = 0;
        self.start_form.follow_focus = false;
        self.start_form.preflight = None;
        self.start_form.start_error = None;
        self.start_form.preflight_error = None;
        self.start_form.show_init_yaml = false;
        let mut effects = Vec::new();
        if self.is_in_maintenance() {
            effects.push(Effect::GetDaemonStatus);
            effects.push(Effect::LoadMigrationPlan);
            return UpdateOutcome::handled(effects);
        }
        if let Some(name) = self.start_workflow().map(str::to_string) {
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
        } else {
            effects.push(Effect::ListWorkflows);
        }
        effects.extend(self.trigger_start_preflight());
        UpdateOutcome::handled(effects)
    }

    fn step_start_workflow(&mut self, delta: isize) -> UpdateOutcome {
        if self.correction.is_some() {
            self.notice = Some("A correction uses the same workflow. Esc cancels.".into());
            return UpdateOutcome::handled(Vec::new());
        }
        if self.workflows.is_empty() {
            return UpdateOutcome::handled(Vec::new());
        }
        let count = self.workflows.len();
        let at = self
            .workflows
            .iter()
            .position(|wf| Some(wf.name.as_str()) == self.start_workflow());
        let next = match (at, delta >= 0) {
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => at.checked_sub(1).unwrap_or(count - 1),
            (None, _) => 0,
        };
        let name = self.workflows.get(next).map(|wf| wf.name.clone());
        if name.as_deref() != self.start_workflow() {
            self.move_start_form_to(name.clone());
        }
        let mut effects = Vec::new();
        if let Some(name) = name {
            effects.push(Effect::GetWorkflow { name: name.clone() });
            effects.push(Effect::GetWorkflowGraph {
                workflow: name,
                run_id: None,
            });
        }
        effects.extend(self.trigger_start_preflight());
        UpdateOutcome::handled(effects)
    }

    fn start_form_fields(&self) -> Vec<StartField> {
        let mut fields = vec![StartField::Workflow, StartField::Request];
        for i in 0..self.start_form.gate_names().len() {
            fields.push(StartField::Gate(i));
        }
        let workflow = self.start_workflow().unwrap_or_default();
        for inp in self.start_form.custom_inputs(workflow) {
            fields.push(StartField::Input(inp.name.clone()));
        }
        fields
    }

    fn fetch_effects_for_run_detail_tab(&mut self, run: &RunView) -> Vec<Effect> {
        match self.run_detail_tab {
            RunDetailTab::Dag => self
                .request_run_graph_if_idle(&run.workflow, &run.id)
                .into_iter()
                .collect(),
            RunDetailTab::Voice => Vec::new(),
            RunDetailTab::Receipt => vec![Effect::GetRunReceipt {
                run_id: run.id.clone(),
            }],
            RunDetailTab::Events => vec![Effect::GetRunEvents {
                run_id: run.id.clone(),
            }],
        }
    }

    fn alloc_config_req_id(&mut self, scope: SettingsScope) -> u64 {
        self.next_config_req_id = self.next_config_req_id.saturating_add(1);
        let req_id = self.next_config_req_id;
        self.config_state_mut(scope).latest_req_id = req_id;
        req_id
    }

    fn fetch_effect_for_settings_scope(&mut self, scope: SettingsScope) -> Effect {
        match scope {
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

    /// Takes any pending external `$EDITOR` request queued by an operator action.
    pub fn take_pending_editor_request(&mut self) -> Option<EditorRequest> {
        self.pending_editor.take()
    }

    /// Processes the outcome of a foreground `$VISUAL`/`$EDITOR` session, either
    /// returning cleanly if untouched, presenting span diagnostics on invalid YAML
    /// or non-zero exit, or dispatching `workflow.check` / `config.check` before CAS save.
    pub fn apply_editor_outcome(&mut self, outcome: EditorOutcome) -> Vec<Effect> {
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
                category: "view",
                label: "Inbox".to_string(),
                hint: "t".to_string(),
                action: PaletteAction::OpenInbox,
            },
            PaletteItem {
                category: "action",
                label: "Start workflow run".to_string(),
                hint: "s".to_string(),
                action: PaletteAction::OpenStartForm,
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
                all.push(PaletteItem {
                    category: "decide",
                    label: format!("Review {} ({})", run.id.short_id(), run.workflow),
                    hint: "waiting".to_string(),
                    action: PaletteAction::OpenWaitingDecision(run.id.clone()),
                });
            }
            all.push(PaletteItem {
                category: "run",
                label: format!(
                    "{} {} ({})",
                    run.id.short_id(),
                    run.workflow,
                    yunta_render::views::run_status_label(run.status)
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
        self.pending_open_run = None;
        self.pending_open_decision_run = None;
        self.pending_open_decision = None;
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
                UpdateOutcome::handled(vec![Effect::GetProviderStatus, Effect::GetProviderModels])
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

    fn is_editor_recovery_locked(&self) -> bool {
        self.screen == ScreenId::EditorDiagnostics && self.editor_recovery.is_some()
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
        if let Some(name) = self.start_workflow().map(str::to_string) {
            return self.request_edit_workflow_by_name(&name);
        }
        if let Some(detail) = &self.start_form.workflow_detail {
            self.previous_screen_before_editor = self.screen;
            self.pending_editor = Some(EditorRequest {
                target: EditorTarget::Workflow {
                    name: detail.name.clone(),
                    place: detail.place.clone(),
                },
                label: format!("{}.yaml", detail.name),
                initial_source: detail.source.clone(),
                expected_revision: Some(detail.revision.clone()),
                jump_line: None,
                save_unchanged: false,
            });
            return UpdateOutcome::handled(Vec::new());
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
        if let Some(detail) = self
            .start_form
            .workflow_detail
            .as_ref()
            .filter(|w| w.name == name)
        {
            self.previous_screen_before_editor = self.screen;
            self.pending_editor = Some(EditorRequest {
                target: EditorTarget::Workflow {
                    name: detail.name.clone(),
                    place: detail.place.clone(),
                },
                label: format!("{}.yaml", detail.name),
                initial_source: detail.source.clone(),
                expected_revision: Some(detail.revision.clone()),
                jump_line: None,
                save_unchanged: false,
            });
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
        if self.connected_role.is_some() && !self.is_admin() {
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
            self.pending_config_edit = Some(scope);
            return UpdateOutcome::handled(vec![self.fetch_effect_for_settings_scope(scope)]);
        }
        if !self.is_admin() {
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
            PaletteAction::OpenInbox => {
                self.screen = ScreenId::Inbox;
                UpdateOutcome::handled(Vec::new())
            }
            PaletteAction::OpenStartForm => self.open_start_form(),
            PaletteAction::OpenRun(run_id) => {
                self.pending_open_run = Some(run_id.clone());
                self.screen = ScreenId::RunMap;
                UpdateOutcome::handled(vec![Effect::GetRun { run_id }])
            }
            PaletteAction::OpenWaitingDecision(run_id) => {
                if let Some(run) = self.runs.iter().find(|r| r.id == run_id).cloned() {
                    return self.open_decision_for_run(&run);
                }
                self.pending_open_decision_run = Some(run_id.clone());
                UpdateOutcome::handled(vec![Effect::GetRun { run_id }])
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
        let max_scroll = crate::views::keymap_max_scroll(self.screen, self.viewport.1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('?' | 'q') => {
                self.show_help = false;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.help_scroll = self.help_scroll.saturating_add(1).min(max_scroll);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.help_scroll = self.help_scroll.saturating_sub(1).min(max_scroll);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageDown => {
                let step = usize::from((self.viewport.1 / 2).max(4));
                self.help_scroll = self.help_scroll.saturating_add(step).min(max_scroll);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::PageUp => {
                let step = usize::from((self.viewport.1 / 2).max(4));
                self.help_scroll = self.help_scroll.saturating_sub(step).min(max_scroll);
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.help_scroll = 0;
                UpdateOutcome::handled(Vec::new())
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.help_scroll = max_scroll;
                UpdateOutcome::handled(Vec::new())
            }
            _ => UpdateOutcome::handled(Vec::new()),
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

    fn handle_providers_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let total = self.provider_ids().len();
        let half_page = usize::from((self.viewport.1 / 2).max(4));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if self.start_form.return_from_setup => {
                self.prepare_start_form()
            }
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
            KeyCode::Char('p') => {
                let Some(provider) = self.provider_ids().get(self.selected_provider).cloned()
                else {
                    return UpdateOutcome::handled(Vec::new());
                };
                if self.is_in_maintenance()
                    || matches!(
                        self.provider_probes.get(&provider),
                        Some(ProviderProbe::Running)
                    )
                {
                    return UpdateOutcome::handled(Vec::new());
                }
                self.provider_probes
                    .insert(provider.clone(), ProviderProbe::Running);
                self.providers_detail_scroll = 0;
                UpdateOutcome::handled(vec![Effect::ProbeProvider { provider }])
            }
            KeyCode::Char('r') => {
                if self.is_in_maintenance() {
                    return UpdateOutcome::handled(vec![
                        Effect::GetDaemonStatus,
                        Effect::LoadMigrationPlan,
                    ]);
                }
                let mut effs = vec![Effect::GetProviderStatus, Effect::GetProviderModels];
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
                    self.last_error = None;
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
        target: None,
        id: run_waiting_id.clone(),
        revision: 4,
        workflow: "fragua".into(),
        project: None,
        status: RunStatus::Waiting,
        stop_reason: None,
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
                    path: NodePath::parse("plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "agent".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "done".into(),
                    visits: 1,
                    parked_by: None,
                },
                NodeRouteView {
                    review_roles: Default::default(),
                    path: NodePath::parse("approve-plan").unwrap_or_else(|_| NodePath::example()),
                    kind: "gate".into(),
                    in_walk: true,
                    excluded_reason: None,
                    status: "waiting".into(),
                    visits: 1,
                    parked_by: Some(dec_seeded.id.clone()),
                },
                NodeRouteView {
                    review_roles: Default::default(),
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
            can_resolve: None,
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
        failures: Vec::new(),
        corrects: None,
        worker_recovery: None,
        work_item_fingerprint: None,
    };

    let run_running = RunView {
        target: None,
        id: run_running_id.clone(),
        revision: 3,
        workflow: "bugfix-repro".into(),
        project: None,
        status: RunStatus::Running,
        stop_reason: None,
        outcome: None,
        request: Some("Investigate rotated signing key 401".into()),
        base_sha: "1112223".into(),
        head_commit: "4445556".into(),
        branch: Some("yunta/auth-rotation".into()),
        route: RouteView {
            stops: Vec::new(),
            nodes: vec![NodeRouteView {
                review_roles: Default::default(),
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
        failures: Vec::new(),
        corrects: None,
        worker_recovery: None,
        work_item_fingerprint: None,
    };

    let run_stopped = RunView {
        target: None,
        id: run_stopped_id,
        revision: 2,
        workflow: "test-coverage".into(),
        project: None,
        status: RunStatus::Stopped,
        stop_reason: Some(yunta_domain::event::StopReason::Person),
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
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        failures: Vec::new(),
        corrects: None,
        worker_recovery: None,
        work_item_fingerprint: None,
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

    let mut app = TuiApp::with_initial_view(InitialView::Runs);
    app.bootstrapped = true;
    app.connected_role = Some(Role::Admin);
    app.connection.last_revision = 4;
    app.runs = vec![run_waiting.clone(), run_running, run_stopped];
    app.selected_run_id = Some(run_waiting_id.clone());
    app.active_run = Some(run_waiting);
    app.workflows = vec![WorkflowSummaryView {
        has_agents: true,
        inputs: Vec::new(),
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
        inputs: vec![WorkflowInputView {
            name: "request".into(),
            kind: WorkflowInputKind::Text,
            required: true,
            default: None,
            description: None,
            values: Vec::new(),
            is_request: true,
        }],
        gates,
    });
    app.workflow_graphs.insert("fragua".into(), graph.clone());
    app.run_graph_revisions.insert(run_waiting_id.clone(), 4);
    app.run_graphs.insert(run_waiting_id, graph);
    app.plan_review = Some(PlanReviewState::new(
        dec_seeded,
        4,
        (DEFAULT_VIEWPORT_COLS, DEFAULT_VIEWPORT_ROWS),
    ));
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
mod decision_receipt_tests {
    use super::*;
    use yunta_protocol::methods::DecisionResolveResult;

    /// Reached by: `crates/tui/src/intent.rs`, `crates/server/src/dispatch.rs`
    #[test]
    fn a_newer_push_before_the_receipt_still_closes_the_answered_review() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let mut receipt = app.active_run.clone().unwrap();
        receipt.revision += 1;
        receipt.decisions[0].open = false;
        let mut latest = receipt.clone();
        latest.revision += 1;
        app.apply_news(News::RunUpdated(latest.clone()));
        app.apply_news(News::DecisionResolved {
            decision_id: receipt.decisions[0].id.clone(),
            resolved: DecisionResolveResult {
                run: receipt,
                rebound: Vec::new(),
                granted: None,
            },
        });
        assert_eq!(app.active_run.as_ref(), Some(&latest));
        assert!(app.plan_review.is_none());
        assert_eq!(app.screen, ScreenId::RunMap);
        assert!(app.connection.stale_notice.is_none());
        assert_eq!(
            app.run_message,
            Some(RunMessage {
                run: latest.id.clone(),
                words: RunWords::said("Decision recorded."),
            })
        );
    }

    #[test]
    fn a_delayed_receipt_preserves_newer_runs_and_the_selected_run() {
        let mut app = seeded_app();
        let answer = app.runs[0].clone();
        let mut latest = answer.clone();
        latest.revision += 1;
        app.upsert_run(latest.clone());
        app.set_active_run(Some(latest.clone()));
        app.apply_news(News::DecisionResolved {
            decision_id: answer.decisions[0].id.clone(),
            resolved: DecisionResolveResult {
                run: answer,
                rebound: Vec::new(),
                granted: None,
            },
        });
        assert_eq!(app.active_run.as_ref(), Some(&latest));
        let other = app.runs[1].clone();
        app.set_active_run(Some(other.clone()));
        app.apply_news(News::DecisionResolved {
            decision_id: latest.decisions[0].id.clone(),
            resolved: DecisionResolveResult {
                run: latest,
                rebound: Vec::new(),
                granted: None,
            },
        });
        assert_eq!(app.active_run.as_ref(), Some(&other));
    }

    #[test]
    fn another_receipt_on_the_same_run_keeps_the_active_review() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let mut receipt = app.active_run.clone().unwrap();
        let original = receipt.decisions[0].id.clone();
        let other = DecisionId::from_parts(43, 21);
        assert_ne!(original, other);
        receipt.revision += 1;
        receipt.decisions.clear();
        app.apply_news(News::DecisionResolved {
            decision_id: other,
            resolved: DecisionResolveResult {
                run: receipt,
                rebound: Vec::new(),
                granted: None,
            },
        });
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert_eq!(app.plan_review.unwrap().decision.id, original);
    }
}

#[cfg(test)]
mod voice_tests {
    use super::*;
    use yunta_protocol::methods::DecisionResolveResult;

    #[test]
    fn steering_stays_on_the_selected_visit_and_rejects_a_replacement() {
        let mut app = seeded_app();
        let mut run = app.runs[0].clone();
        run.status = RunStatus::Running;
        run.sessions = (0..2)
            .map(|i| yunta_protocol::views::SessionView {
                id: yunta_domain::id::SessionId::from_parts(17, i as u128),
                node: run.route.nodes[i].path.clone(),
                visit: 1,
                active: true,
                parked: false,
                accounting: None,
                runner: "test".into(),
                provider: "test".into(),
                model: "test".into(),
                backend: yunta_domain::launch::SandboxBackend::External,
            })
            .collect();
        app.set_active_run(Some(run.clone()));
        app.selected_node = 1;
        app.session_action(false);
        app.steer_input.insert_paste("Keep this");
        assert_eq!(app.draft_agent().unwrap().id, run.sessions[1].id);
        run.sessions[1].active = false;
        app.set_active_run(Some(run.clone()));
        assert!(app.draft_agent().is_none());
        app.handle_steer_input_key(KeyEvent::plain(KeyCode::Enter));
        assert_eq!(app.steer_input.as_str(), "Keep this");
        app.session_action(false);
        assert!(app.steer_input.as_str().is_empty());
        assert_eq!(app.draft_agent().unwrap().id, run.sessions[0].id);
    }

    #[test]
    fn live_shortcut_keeps_only_the_selected_runs_voice() {
        let mut app = seeded_app();
        let first = app.runs[0].id.clone();
        let second = app.runs[1].id.clone();
        app.apply_news(News::VoiceReceived(VoiceMessage {
            run_id: first,
            session_id: yunta_domain::id::SessionId::example(),
            seq: 1,
            tool_call: None,
            turn: Some(1),
            kind: "voice".into(),
            text: "First run".into(),
        }));
        assert_eq!(app.voice.len(), 1);
        app.voice_tailing = false;
        app.voice_scroll = 3;
        app.voice_unread_below = 5;
        app.apply_news(News::RunLoaded(app.runs[0].clone()));
        assert_eq!(app.voice.len(), 1);
        assert!(!app.voice_tailing);
        app.selected_run_id = Some(second.clone());
        app.handle_runs_key(KeyEvent::plain(KeyCode::Char(' ')));
        app.handle_runs_key(KeyEvent::plain(KeyCode::Char('v')));
        assert_eq!(app.screen, ScreenId::LiveSession);
        assert_eq!(app.active_run.as_ref().unwrap().id, second);
        assert!(app.voice.is_empty());
        assert!(app.voice_tailing);
        assert_eq!(app.voice_scroll, 0);
        assert_eq!(app.voice_unread_below, 0);
    }

    /// Reached by: `crates/render/src/voice.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn tool_updates_replace_in_place_and_t_reveals_the_group_in_both_live_panes() {
        let mut app = seeded_app();
        let run = app.runs[0].clone();
        app.active_run = Some(run.clone());
        for (seq, id, kind) in [
            (1, 1, "tool_started"),
            (2, 2, "tool_started"),
            (3, 2, "tool_error"),
            (4, 1, "tool_finished"),
            (2, 2, "tool_started"),
        ] {
            app.apply_news(News::VoiceReceived(VoiceMessage {
                run_id: run.id.clone(),
                session_id: yunta_domain::id::SessionId::example(),
                seq,
                turn: Some(1),
                kind: kind.into(),
                text: "check".into(),
                tool_call: Some(Box::new(yunta_protocol::views::ToolCallView {
                    id,
                    name: "Check".into(),
                    command: Some(format!("test {id}")),
                    result: Some(format!("output {id}")),
                    duration_ms: Some(1100),
                    ..Default::default()
                })),
            }));
        }
        assert_eq!(app.voice.len(), 2);
        let summary = app.voice_lines(78).join("\n");
        assert!(
            summary.contains("2 tools · 1 failed")
                && summary.contains("output 2")
                && !summary.contains("output 1"),
            "{summary}"
        );
        app.run_detail_tab = RunDetailTab::Voice;
        let toggle = KeyEvent::plain(KeyCode::Char('t'));
        app.handle_run_map_key(toggle);
        let expanded = app.voice_lines(78).join("\n");
        assert!(
            expanded.contains("output 1")
                && expanded.contains("test 2")
                && expanded.contains("1.1 s"),
            "{expanded}"
        );
        app.handle_live_session_key(toggle);
        assert!(!app.voice_tools_open);
    }

    #[test]
    fn voice_joins_before_wrapping_and_scrolls_by_visible_line() {
        let mut app = seeded_app();
        let run = app.runs[0].clone();
        app.active_run = Some(run.clone());
        app.viewport = (80, 24);
        for (seq, turn, kind, text) in [
            (9, 1, "voice", "I asked yo"),
            (10, 1, "voice", "u three questions.\n\n- **Which laye"),
            (10, 1, "voice", "u three questions.\n\n- **Which laye"),
            (11, 1, "voice", "r:** docs"),
            (12, 1, "tool", "Bash"),
            (13, 1, "voice", "Done"),
            (14, 2, "voice", "New turn"),
            (16, 2, "voice", "After gap"),
        ] {
            app.apply_news(News::VoiceReceived(VoiceMessage {
                run_id: run.id.clone(),
                session_id: yunta_domain::id::SessionId::example(),
                seq,
                tool_call: None,
                turn: Some(turn),
                kind: kind.into(),
                text: text.into(),
            }));
        }
        assert_eq!(
            app.voice_lines(78),
            [
                "[#9 voice] I asked you three questions.",
                "",
                "- **Which layer:** docs",
                "[#12 tool] Bash",
                "[#13 voice] Done",
                "[#14 voice] New turn",
                "[#16 voice] After gap"
            ]
        );
        app.voice.back_mut().unwrap().text = "text ".repeat(400);
        let tail = app.voice_tail_start();
        assert!(tail > 1);
        app.handle_live_session_key(KeyEvent::plain(KeyCode::Up));
        assert_eq!(app.voice_scroll, tail - 1);
        assert!(!app.voice_tailing);
        app.handle_live_session_key(KeyEvent::plain(KeyCode::Down));
        assert!(app.voice_tailing);
    }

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

        // Delayed asynchronous navigation (RunLoaded / DecisionLoaded / RunStarted / DecisionResolved)
        // must not leave EditorDiagnostics and strand recovery.
        let sample = seeded_app();
        let delayed_run = sample.runs[0].clone();
        let mut delayed_dec = yunta_render::stories::sample_plan_review_decision();
        delayed_dec.run = delayed_run.id.clone();
        app.pending_open_run = Some(delayed_run.id.clone());
        app.pending_open_decision_run = Some(delayed_run.id.clone());
        app.pending_open_decision = Some(delayed_dec.id.clone());
        let _ = app.apply_news(News::RunLoaded(delayed_run.clone()));
        assert_eq!(
            app.screen,
            ScreenId::EditorDiagnostics,
            "delayed RunLoaded must not hijack EditorDiagnostics and strand recovery"
        );
        let _ = app.apply_news(News::DecisionLoaded {
            decision: delayed_dec,
            revision: Some(delayed_run.revision),
        });
        assert_eq!(
            app.screen,
            ScreenId::EditorDiagnostics,
            "delayed DecisionLoaded must not hijack EditorDiagnostics and strand recovery"
        );
        let _ = app.apply_news(News::RunStarted(delayed_run.clone()));
        assert_eq!(
            app.screen,
            ScreenId::EditorDiagnostics,
            "delayed RunStarted must not hijack EditorDiagnostics and strand recovery"
        );
        let _ = app.apply_news(News::DecisionResolved {
            decision_id: DecisionId::example(),
            resolved: DecisionResolveResult {
                run: delayed_run,
                rebound: Vec::new(),
                granted: None,
            },
        });
        assert_eq!(
            app.screen,
            ScreenId::EditorDiagnostics,
            "delayed DecisionResolved must not hijack EditorDiagnostics and strand recovery"
        );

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
