//! Shared reactive desktop workstation store (`Entity<DesktopStore>`).
//!
//! Holds all daemon snapshots, per-session continuity state (tabs, open file,
//! scroll offsets, cursor, steer drafts, passage-keyed note drafts, opened
//! places), multi-window tear-off tracking, 2-step confirmation arming and
//! safety gates, operational states, and `Cmd+K` fuzzy continuity search.
//!
//! Both the main window and every torn-off window observe the same
//! `Entity<DesktopStore>`, keeping all views synchronized within one frame.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::AnyWindowHandle;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use yunta_domain::edit::{apply_edit, WorkflowEdit};
use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::workspaces::{Access, Workspace, WorkspaceListResult};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    KnowledgeSearchHit, MergeQueueStatusView, Method, ProviderProbeResult, Role, RunRequest,
};
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionSummaryView, DecisionView, GrantProposalView,
    MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity, NoteDestination,
    PackSummary, PendingMigrationView, PreflightIssue, PreflightIssueKind, PreflightReport,
    ProjectInitView, ProviderModelCatalogView, ProviderStatusView, RemediationAction, RunView,
    SubscriptionEvent, VoiceCursor, VoiceMessage, WorkflowCheckView, WorkflowDiagnosticView,
    WorkflowInputView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::plan::option_label;

use crate::actions::PRIMARY_MOD_LABEL;
use crate::geometry::{
    PersistedWorkspaceGeometry, WindowGeometry, MAX_BOTTOM_DOCK_PX, MAX_LEFT_DOCK_PX,
    MAX_RIGHT_DOCK_PX, MIN_BOTTOM_DOCK_PX, MIN_LEFT_DOCK_PX, MIN_RIGHT_DOCK_PX,
};
use crate::preview::build_preview_dataset;
use crate::theme::DesktopTheme;
use crate::workspaces_model::{
    effective_project_access, InitiativePanelState, WorkInboxState, WorkspaceAdminState,
};

/// Minimum delay in milliseconds after arming a Layer 2 confirmation before `Cmd+Enter`
/// or Confirm can submit, preventing accidental double-keythrough.
pub const CONFIRMATION_ARM_LOCK_MS: u64 = 400;

/// Maximum retained voice entries per run to keep memory bounded during long sessions.
const MAX_VOICE_ENTRIES_PER_RUN: usize = 20_000;

/// Maximum preview lines shown in the right-hand preview pane of the `Cmd+K` palette.
const MAX_PALETTE_PREVIEW_LINES: usize = 20;

/// Maximum number of local worktree files scanned for the left Files dock and `Cmd+K`.
const MAX_SCANNED_WORKTREE_FILES: usize = 2_000;

/// Maximum number of directories traversed during one local worktree scan, bounding traversal cost.
const MAX_SCANNED_WORKTREE_DIRS: usize = 500;

/// Maximum bytes read from disk when previewing a local worktree file buffer (`64 KiB`).
const MAX_FILE_PREVIEW_BYTES: usize = 64 * 1024;

/// Maximum undo snapshots retained per open workflow canvas editor (`64`).
const MAX_WORKFLOW_UNDO_DEPTH: usize = 64;

/// Synthetic session identifier used when no runs exist yet.
pub const OVERVIEW_SESSION_ID: &str = "workspace";

/// On-demand control-plane sections reachable instantaneously via `Cmd+K`, `Cmd+N`, or `Cmd+,`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FactorySection {
    Inbox,
    Workflows,
    StartRun,
    Runs,
    Delivery,
    Workspaces,
    Health,
    Knowledge,
    Settings,
    Migrations,
    Packs,
    Providers,
}

impl FactorySection {
    /// Ordered list of all on-demand control-plane sections.
    pub const ALL: [Self; 12] = [
        Self::Inbox,
        Self::Runs,
        Self::Workflows,
        Self::Delivery,
        Self::StartRun,
        Self::Workspaces,
        Self::Health,
        Self::Knowledge,
        Self::Settings,
        Self::Migrations,
        Self::Packs,
        Self::Providers,
    ];

    /// Short title shown in tabs, headers, and `Cmd+K`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inbox => "Inbox",
            Self::Workflows => "Workflows",
            Self::StartRun => "New run",
            Self::Runs => "Runs",
            Self::Delivery => "Delivery",
            Self::Workspaces => "Workspaces",
            Self::Health => "Health",
            Self::Knowledge => "Knowledge",
            Self::Settings => "Settings",
            Self::Migrations => "Migrations",
            Self::Packs => "Packs",
            Self::Providers => "Providers",
        }
    }

    /// Concise description shown in `Cmd+K` search results.
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Inbox => "Decisions, stopped checks and delivery receipts",
            Self::Workflows => "Inspect workflow routes and open YAML in Workflow Studio",
            Self::StartRun => "Preflight readiness check, project setup, and workflow launch",
            Self::Runs => "Inspect active runs, history and receipts",
            Self::Delivery => "Merge queue, work items and multi-repository initiatives",
            Self::Workspaces => {
                "Organizations, teams, workspaces, project access, channels, operations, and automations"
            }
            Self::Health => "Four-quadrant flow, quality, harness, and token telemetry",
            Self::Knowledge => "Federated knowledge sources, search, and learning proposals",
            Self::Settings => "Three-scope Person, Project, and Organization configuration",
            Self::Migrations => "Storage schema, projections, and configuration migrations",
            Self::Packs => "Installed workflow and prompt packs",
            Self::Providers => "Configured provider CLIs, auto defaults, and model catalogs",
        }
    }

    /// Single-character glyph shown on tabs.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Inbox => "◆",
            Self::Workflows => "◇",
            Self::StartRun => "▶",
            Self::Runs => "▤",
            Self::Delivery => "⇢",
            Self::Workspaces => "◫",
            Self::Health => "◈",
            Self::Knowledge => "✦",
            Self::Settings => "⚙",
            Self::Migrations => "⇅",
            Self::Packs => "⊞",
            Self::Providers => "◉",
        }
    }
}

/// Delivery keeps its active tab while a run is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkSubtab {
    WorkItems,
    MergeQueue,
    Initiatives,
}

/// Configuration layer scope selectable inside the `Settings` view (`Cmd+,`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConfigScope {
    Person,
    Project,
    Organization,
}

impl ConfigScope {
    /// Ordered list of all three configuration scopes.
    pub const ALL: [Self; 3] = [Self::Person, Self::Project, Self::Organization];

    /// Protocol scope string accepted by `config.get` and `config.save`.
    #[must_use]
    pub const fn api_scope(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Project => "project",
            Self::Organization => "org",
        }
    }

    /// Human-readable tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Person => "Person",
            Self::Project => "Project",
            Self::Organization => "Organization",
        }
    }
}

/// Diff presentation mode inside the GPU Plan Review Desk (`Cmd+Shift+D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffViewMode {
    Unified,
    Split,
}

impl DiffViewMode {
    /// Toggles between unified and side-by-side split diff modes.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Unified => Self::Split,
            Self::Split => Self::Unified,
        }
    }

    /// Concise button label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unified => "Unified",
            Self::Split => "Split",
        }
    }
}

/// All seven places inside the Plan Review Desk navigation rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanPlace {
    Summary,
    Design,
    Tasks,
    Diff,
    Proof,
    Questions,
    FindingsNotes,
}

impl PlanPlace {
    /// Complete ordered list of all seven Plan Review Desk places.
    pub const ALL: [Self; 7] = [
        Self::Summary,
        Self::Design,
        Self::Tasks,
        Self::Diff,
        Self::Proof,
        Self::Questions,
        Self::FindingsNotes,
    ];

    /// Display title rendered inside the left place rail.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Summary => "Summary",
            Self::Design => "Design",
            Self::Tasks => "Tasks",
            Self::Diff => "Code Diff",
            Self::Proof => "Proof",
            Self::Questions => "Questions",
            Self::FindingsNotes => "Findings & Notes",
        }
    }

    /// Stable key recorded in `SessionContinuity::opened_places`.
    #[must_use]
    pub const fn place_key(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Design => "design",
            Self::Tasks => "tasks",
            Self::Diff => "diff",
            Self::Proof => "proof",
            Self::Questions => "questions",
            Self::FindingsNotes => "findings",
        }
    }
}

/// Interactive state for the Plan Review Desk shared between main and tear-off windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanReviewUiState {
    pub active_place: PlanPlace,
    pub diff_mode: DiffViewMode,
    pub show_proof: bool,
}

impl Default for PlanReviewUiState {
    fn default() -> Self {
        Self {
            active_place: PlanPlace::Summary,
            diff_mode: DiffViewMode::Unified,
            show_proof: true,
        }
    }
}

/// Interactive state for one open workflow DAG canvas + synced lossless YAML editor.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowEditorState {
    pub name: String,
    pub place: WorkflowPlace,
    pub saved_source: String,
    pub draft_source: String,
    pub revision: Option<String>,
    pub check_view: Option<WorkflowCheckView>,
    pub check_is_server: bool,
    pub server_checked_source: Option<String>,
    pub last_server_check: Option<WorkflowCheckView>,
    pub selected_node: Option<String>,
    pub focus_connections: bool,
    pub connect_from_node: Option<String>,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub undo_stack: Vec<String>,
    pub redo_stack: Vec<String>,
    pub conflict_notice: Option<String>,
    pub conflict_found_revision: Option<Option<String>>,
    pub show_yaml_pane: bool,
}

impl WorkflowEditorState {
    /// Initializes an editor from a loaded [`WorkflowSourceView`].
    #[must_use]
    pub fn from_source_view(view: WorkflowSourceView) -> Self {
        Self::open(view.name, view.place, view.source, Some(view.revision))
    }

    fn open(name: String, place: WorkflowPlace, source: String, revision: Option<String>) -> Self {
        let mut st = Self {
            name,
            place,
            saved_source: if revision.is_some() {
                source.clone()
            } else {
                String::new()
            },
            draft_source: source,
            revision,
            check_view: None,
            check_is_server: false,
            server_checked_source: None,
            last_server_check: None,
            selected_node: None,
            focus_connections: false,
            connect_from_node: None,
            zoom: 1.0,
            pan_x: 24.0,
            pan_y: 24.0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            conflict_notice: None,
            conflict_found_revision: None,
            show_yaml_pane: true,
        };
        st.run_local_check();
        st
    }

    /// Returns `true` when unsaved edits exist relative to the last loaded or saved revision.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.draft_source != self.saved_source
    }

    /// Clears CAS save conflict banners (invoked on edit or save-place change).
    pub fn clear_conflict(&mut self) {
        self.conflict_notice = None;
        self.conflict_found_revision = None;
    }

    /// Switches target save place (`Project` vs `Person`), clears stale CAS conflicts,
    /// and clears the prior place's revision so saves against the new place do not send
    /// the old place's SHA-256.
    pub fn set_place(&mut self, place: WorkflowPlace) {
        if self.place != place {
            self.place = place;
            self.revision = None;
            self.clear_conflict();
        }
    }

    /// Applies one comment-preserving [`WorkflowEdit`] to `draft_source`, pushing undo history
    /// and refreshing local diagnostics immediately.
    pub fn apply_workflow_edit(&mut self, edit: &WorkflowEdit) -> Result<(), String> {
        self.apply_workflow_edits(std::slice::from_ref(edit))
    }

    pub(crate) fn apply_workflow_edits(&mut self, edits: &[WorkflowEdit]) -> Result<(), String> {
        let mut updated = self.draft_source.clone();
        for edit in edits {
            if let WorkflowEdit::Connect { from, to } = edit {
                if let Ok(wf) = yunta_domain::workflow::parse_workflow(&updated) {
                    let parents: BTreeMap<_, _> = wf
                        .nodes
                        .iter()
                        .map(|(id, n)| (id.as_str(), &n.common.after))
                        .collect();
                    if !parents.contains_key(from.as_str()) {
                        return Err(format!("No upstream node named {from}."));
                    }
                    let mut stack = vec![from.as_str()];
                    let mut child = BTreeMap::from([(from.as_str(), to.as_str())]);
                    while let Some(id) = stack.pop() {
                        if id == to {
                            let mut path = vec![from.as_str(), to.as_str()];
                            let mut current = to.as_str();
                            while current != from {
                                let Some(next) = child.get(current) else {
                                    break;
                                };
                                current = next;
                                path.push(current);
                            }
                            return Err(format!(
                                "This dependency creates a cycle · {}",
                                path.join(" → ")
                            ));
                        }
                        if let Some(dependencies) = parents.get(id) {
                            for (_, dep) in *dependencies {
                                if !child.contains_key(dep.as_str()) {
                                    child.insert(dep.as_str(), id);
                                    stack.push(dep.as_str());
                                }
                            }
                        }
                    }
                }
            }
            updated = apply_edit(&updated, edit).map_err(|error| error.to_string())?;
        }
        self.set_draft_source(updated);
        Ok(())
    }

    /// Replaces `draft_source` from raw YAML text edits, recording undo state and clearing conflicts.
    pub fn set_draft_source(&mut self, next: String) {
        if next == self.draft_source {
            return;
        }
        self.push_undo(self.draft_source.clone());
        self.draft_source = next;
        self.redo_stack.clear();
        self.clear_conflict();
        self.run_local_check();
    }

    /// Undoes the previous workflow YAML edit.
    pub fn undo(&mut self) {
        if let Some(prev) = self.undo_stack.pop() {
            self.redo_stack.push(self.draft_source.clone());
            self.draft_source = prev;
            self.clear_conflict();
            self.run_local_check();
        }
    }

    /// Re-applies the last undone workflow YAML edit.
    pub fn redo(&mut self) {
        if let Some(next) = self.redo_stack.pop() {
            self.push_undo(self.draft_source.clone());
            self.draft_source = next;
            self.clear_conflict();
            self.run_local_check();
        }
    }

    /// Applies an authoritative daemon `workflow.check` result for `checked_source`.
    ///
    /// Ignores stale responses when `draft_source` has already changed, and caches the
    /// server result so subsequent local syntax checks never overwrite server diagnostics
    /// with a false green `"valid"` badge.
    pub fn apply_server_check(&mut self, checked_source: String, check: WorkflowCheckView) {
        if checked_source != self.draft_source {
            return;
        }
        self.server_checked_source = Some(checked_source);
        self.last_server_check = Some(check.clone());
        self.check_view = Some(check);
        self.check_is_server = true;
    }

    /// Runs instant client-side workflow syntax validation via `yunta_domain::workflow::parse_workflow`
    /// while preserving prior server-reported semantic diagnostics until re-checked by the daemon.
    pub fn run_local_check(&mut self) {
        match yunta_domain::workflow::parse_workflow(&self.draft_source) {
            Ok(_) => {
                if self.server_checked_source.as_deref() == Some(self.draft_source.as_str()) {
                    if let Some(ref server) = self.last_server_check {
                        self.check_view = Some(server.clone());
                        self.check_is_server = true;
                        return;
                    }
                }
                if let Some(ref server) = self.last_server_check {
                    if !server.ok {
                        self.check_view = Some(server.clone());
                        self.check_is_server = false;
                        return;
                    }
                }
                self.check_view = Some(WorkflowCheckView {
                    ok: true,
                    diagnostics: Vec::new(),
                });
                self.check_is_server = false;
            }
            Err(err) => {
                let (line, column, length) = err.span.to_caret(&self.draft_source);
                self.check_view = Some(WorkflowCheckView {
                    ok: false,
                    diagnostics: vec![WorkflowDiagnosticView {
                        rule: "workflow_syntax".to_string(),
                        message: err.to_string(),
                        fix: "Fix the YAML syntax or schema rule highlighted in the editor."
                            .to_string(),
                        line: Some(line),
                        column: Some(column),
                        length: Some(length),
                    }],
                });
                self.check_is_server = false;
            }
        }
    }

    fn push_undo(&mut self, snapshot: String) {
        self.undo_stack.push(snapshot);
        if self.undo_stack.len() > MAX_WORKFLOW_UNDO_DEPTH {
            self.undo_stack.remove(0);
        }
    }
}

/// Interactive state for one configuration scope inside the `Settings` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigScopeEditorState {
    pub scope: ConfigScope,
    pub saved_source: String,
    pub draft_source: String,
    pub revision: Option<String>,
    pub read_only: bool,
    pub conflict_notice: Option<String>,
    pub conflict_found_revision: Option<Option<String>>,
    pub show_diff_preview: bool,
    pub(crate) saving: bool,
    pub(crate) fields: Result<yunta_domain::settings::ConfigForm, String>,
    pub(crate) preview_error: Option<String>,
}

impl ConfigScope {
    pub(crate) fn form(
        self,
        source: &str,
        edits: &[yunta_domain::settings::ConfigEdit],
    ) -> Result<yunta_domain::settings::ConfigForm, String> {
        use yunta_domain::config::ConfigScope as Scope;
        let layer = match self {
            Self::Project => Scope::Project,
            Self::Person => Scope::Person,
            Self::Organization => {
                return serde_json::from_str(source)
                    .map(|values| yunta_domain::settings::ConfigForm {
                        source: source.into(),
                        values,
                        fields: Vec::new(),
                        catalog: None,
                    })
                    .map_err(|e| e.to_string());
            }
        };
        yunta_domain::settings::form(source, layer, edits, None)
    }
}

impl ConfigScopeEditorState {
    /// Creates an editor state from a loaded [`ConfigSourceView`].
    #[must_use]
    pub fn from_source_view(scope: ConfigScope, view: ConfigSourceView) -> Self {
        Self {
            scope,
            saving: false,
            fields: scope.form(&view.source, &[]),
            preview_error: None,
            saved_source: view.source.clone(),
            draft_source: view.source,
            revision: view.revision,
            read_only: scope == ConfigScope::Organization,
            conflict_notice: None,
            conflict_found_revision: None,
            show_diff_preview: false,
        }
    }

    /// Returns `true` when editable draft text differs from the saved revision.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.read_only && self.draft_source != self.saved_source
    }
}

/// Descriptor of a daemon target surfaced in the titlebar switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonOption {
    pub id: String,
    pub label: String,
    pub is_remote: bool,
    pub is_preview: bool,
}

impl DaemonOption {
    /// Stable identifier used when no server or local daemon target is configured yet.
    pub const UNCONFIGURED_ID: &'static str = "unconfigured";

    /// Returns `true` when the desktop has no configured server yet (for example Windows
    /// launched without `--server` or `--preview`).
    #[must_use]
    pub fn is_unconfigured(&self) -> bool {
        self.id == Self::UNCONFIGURED_ID
    }
}

/// Pending explicit program launch inside the embedded Unix PTY (used for terminal `$EDITOR`s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLaunchRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

/// Registered repository project returned by `project.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub name: String,
    pub path: String,
}

/// Server-wide access notice shown before saving a new workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceCreationNotice {
    /// Confirmed unmanaged server: saving creates the first workspace and enables checks server-wide.
    FirstWorkspace,
    /// Empty catalog with unavailable server state: warn conditionally without assuming server state.
    PossibleFirstWorkspace,
    /// Empty catalog on a server where project access checks remain active.
    ManagedEmpty,
    /// One or more workspaces exist in the catalog.
    Managed,
}

impl WorkspaceCreationNotice {
    /// Returns the prominent warning shown before saving when server-wide checks may turn on.
    #[must_use]
    pub const fn warning_banner(self) -> Option<&'static str> {
        match self {
            Self::FirstWorkspace => Some(
                "Saving the first organization or workspace activates project access checks across the entire server, including unassigned projects. Removing the last record keeps these checks active.",
            ),
            Self::PossibleFirstWorkspace => Some(
                "If this is the server's first organization or workspace, saving activates project access checks across the entire server, including unassigned projects. Removing the last record keeps these checks active.",
            ),
            Self::ManagedEmpty | Self::Managed => None,
        }
    }

    /// Returns the guidance shown under the workspace name field during creation.
    #[must_use]
    pub const fn creation_hint(self) -> &'static str {
        match self {
            Self::ManagedEmpty => {
                "Project access checks remain active across the server. Choose registered projects, and configure members, teams, or routing rules in Workspaces."
            }
            Self::FirstWorkspace | Self::PossibleFirstWorkspace | Self::Managed => {
                "Choose registered projects. Configure members, teams, channels, operations, and automations directly in Workspaces."
            }
        }
    }
}

/// Product workspace selection shared by the sessions dock and the Start Run form.
#[derive(Debug, Clone, Default)]
pub struct WorkspacePicker {
    pub items: Vec<Workspace>,
    pub workflows: Vec<WorkflowSummaryView>,
    pub can_manage: bool,
    /// Server-reported `workspace.enabled` state when available (`None` if unavailable).
    pub access_checks_enabled: Option<bool>,
    pub selected: Option<String>,
    pub project: Option<String>,
    pub draft: Option<Workspace>,
    pub saving: bool,
    pub error: Option<String>,
}

impl WorkspacePicker {
    /// Classifies which access notice applies before saving a new workspace.
    #[must_use]
    pub fn creation_notice(&self) -> WorkspaceCreationNotice {
        if !self.items.is_empty() {
            return WorkspaceCreationNotice::Managed;
        }
        match self.access_checks_enabled {
            Some(false) => WorkspaceCreationNotice::FirstWorkspace,
            Some(true) => WorkspaceCreationNotice::ManagedEmpty,
            None => WorkspaceCreationNotice::PossibleFirstWorkspace,
        }
    }

    pub fn active(&self) -> Option<&Workspace> {
        let id = self.selected.as_ref()?;
        self.items.iter().find(|w| &w.id == id)
    }

    pub fn allows_run(&self) -> bool {
        if self.selected.is_none() {
            return true;
        }
        let (Some(workspace), Some(project)) = (self.active(), &self.project) else {
            return false;
        };
        effective_project_access(workspace, project).is_some_and(|access| access >= Access::Run)
    }

    pub fn new_workspace(&self) -> Result<Workspace, String> {
        let mut draft = self.draft.clone().ok_or("Open New workspace first.")?;
        draft.name = draft.name.trim().to_owned();
        draft.id = draft
            .name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .to_ascii_lowercase();
        if self.items.iter().any(|w| w.id == draft.id) {
            return Err("A workspace already uses this name.".into());
        }
        draft.validate(&self.items).map_err(str::to_owned)?;
        Ok(draft)
    }
}

/// Live transport health shown in the status bar and titlebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Preview,
    Disconnected(String),
}

/// Workstation operational mode across all seven supported states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationalState {
    Normal,
    Empty,
    Loading,
    Error(String),
    ReadOnly(String),
    Round3(String),
    PolicyOff(String),
}

impl OperationalState {
    /// Concise status pill label shown in the status bar when non-normal.
    #[must_use]
    pub fn badge_label(&self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::Empty => Some("Empty"),
            Self::Loading => Some("Loading"),
            Self::Error(_) => Some("Error"),
            Self::ReadOnly(_) => Some("Read-only"),
            Self::Round3(_) => Some("Round 3"),
            Self::PolicyOff(_) => Some("Policy off"),
        }
    }
}

/// Which dock or pane currently owns keyboard focus inside the main window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FocusedPane {
    Sessions,
    Files,
    #[default]
    Center,
    Agent,
    Terminal,
}

/// Identifies which OS window originated an action or armed confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowOrigin {
    Main,
    TearOff(u64),
}

/// Content kind opened inside a center editor tab or torn-off window.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabKind {
    Session {
        run_id: RunId,
    },
    PlanReview {
        run_id: RunId,
        decision_id: DecisionId,
    },
    File {
        path: String,
        line: Option<u32>,
    },
    Workflow {
        name: String,
    },
    FactoryView {
        section: FactorySection,
    },
}

/// One tab open in a session's center pane group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorTab {
    pub id: String,
    pub title: String,
    pub kind: TabKind,
    pub dirty: bool,
}

impl EditorTab {
    /// Creates a tab showing the live session overview for `run`.
    #[must_use]
    pub fn session(run: &RunView) -> Self {
        let short = run.id.short_id();
        Self {
            id: format!("session:{}", run.id),
            title: format!(
                "{} · r/{short}",
                run.target
                    .as_ref()
                    .and_then(|t| t.work_item.as_deref())
                    .or(run.request.as_deref())
                    .unwrap_or(&run.workflow)
                    .chars()
                    .take(38)
                    .collect::<String>()
            ),
            kind: TabKind::Session {
                run_id: run.id.clone(),
            },
            dirty: false,
        }
    }

    /// Creates a Plan Review tab for `(run_id, decision_id)`.
    #[must_use]
    pub fn plan_review(run_id: RunId, decision_id: DecisionId, label: impl Into<String>) -> Self {
        Self {
            id: format!("plan:{run_id}:{decision_id}"),
            title: label.into(),
            kind: TabKind::PlanReview {
                run_id,
                decision_id,
            },
            dirty: false,
        }
    }

    /// Creates a file inspector tab for `path` at optional 1-based `line`.
    #[must_use]
    pub fn file(path: impl Into<String>, line: Option<u32>) -> Self {
        let p = path.into();
        let basename = Path::new(&p)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(p.as_str())
            .to_string();
        Self {
            id: format!("file:{p}"),
            title: basename,
            kind: TabKind::File { path: p, line },
            dirty: false,
        }
    }

    /// Creates a workflow editor/inspector tab for `name`.
    #[must_use]
    pub fn workflow(name: impl Into<String>) -> Self {
        let wf = name.into();
        Self {
            id: format!("workflow:{wf}"),
            title: format!("{wf}.yaml"),
            kind: TabKind::Workflow { name: wf },
            dirty: false,
        }
    }

    /// Creates an on-demand factory control-plane view tab for `section`.
    #[must_use]
    pub fn factory_view(section: FactorySection) -> Self {
        let slug = section.label().to_ascii_lowercase().replace(' ', "-");
        Self {
            id: format!("factory:{slug}"),
            title: section.label().to_string(),
            kind: TabKind::FactoryView { section },
            dirty: false,
        }
    }

    /// Short glyph displayed beside the tab title.
    #[must_use]
    pub const fn glyph(&self) -> &'static str {
        match self.kind {
            TabKind::PlanReview { .. } => "◆",
            TabKind::Session { .. } => "●",
            TabKind::File { .. } => "≡",
            TabKind::Workflow { .. } => "◇",
            TabKind::FactoryView { section } => section.glyph(),
        }
    }
}

/// Git file status letter for the left Files dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeFileStatus {
    Modified,
    Added,
    Deleted,
    Unmodified,
}

impl WorktreeFileStatus {
    /// Single-letter status indicator (`M`, `A`, `D`, or blank).
    #[must_use]
    pub const fn letter(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Unmodified => " ",
        }
    }
}

/// One file entry inside a run's worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFileEntry {
    pub path: String,
    pub status: WorktreeFileStatus,
    pub additions: usize,
    pub deletions: usize,
}

/// One entry in the virtualized agent voice stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceEntryKind {
    AgentProse,
    OperatorSteer,
    ToolCall {
        tool: String,
        argument: String,
        status: String,
        duration: Option<String>,
        output: String,
    },
    SystemNotice,
}

/// Single item rendered in the virtualized `uniform_list` agent dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceEntry {
    pub seq: u64,
    pub kind: VoiceEntryKind,
    pub text: String,
    pub expanded: bool,
    pub source: Option<yunta_domain::id::SessionId>,
    pub(crate) cursor: Option<VoiceCursor>,
    pub(crate) group_open: Option<bool>,
}

impl VoiceEntry {
    /// Creates an agent prose stream entry.
    #[must_use]
    pub fn agent(seq: u64, text: impl Into<String>) -> Self {
        Self {
            seq,
            kind: VoiceEntryKind::AgentProse,
            text: text.into(),
            expanded: false,
            source: None,
            cursor: None,
            group_open: None,
        }
    }

    /// Creates a left-aligned operator steer entry.
    #[must_use]
    pub fn steer(seq: u64, text: impl Into<String>) -> Self {
        Self {
            seq,
            kind: VoiceEntryKind::OperatorSteer,
            text: text.into(),
            expanded: false,
            source: None,
            cursor: None,
            group_open: None,
        }
    }

    /// Creates a collapsible tool-call pill entry.
    #[must_use]
    pub fn tool(
        seq: u64,
        tool: impl Into<String>,
        argument: impl Into<String>,
        status: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        let t = tool.into();
        let a = argument.into();
        let text = format!("{t} {a}");
        Self {
            seq,
            kind: VoiceEntryKind::ToolCall {
                tool: t,
                argument: a,
                status: status.into(),
                duration: None,
                output: output.into(),
            },
            text,
            expanded: false,
            source: None,
            cursor: None,
            group_open: None,
        }
    }

    /// Converts a protocol [`VoiceMessage`] into a structured [`VoiceEntry`].
    #[must_use]
    pub fn from_protocol(msg: VoiceMessage) -> Self {
        let cursor = msg.cursor();
        let mut entry = if let Some(tool) = msg.tool_call.as_deref() {
            use yunta_render::voice::{details, duration, preview, status};
            let state = status(&msg.kind);
            let mut entry = Self::tool(
                msg.seq,
                &tool.name,
                preview(tool),
                state,
                details(tool, state),
            );
            if let VoiceEntryKind::ToolCall {
                duration: elapsed, ..
            } = &mut entry.kind
            {
                *elapsed = tool.duration_ms.map(duration);
            }
            entry
        } else {
            match msg.kind.as_str() {
                "steer" | "human" => Self::steer(msg.seq, msg.text),
                "tool" | "tool_call" | "tool_result" | "tool_error" | "tool_finished"
                | "tool_started" => {
                    let (tool, rest) = msg.text.split_once(" (").unwrap_or((&msg.text, ""));
                    let marker = rest.split_once(')').map(|(phase, _)| phase);
                    let phase = match msg.kind.as_str() {
                        "tool_error" => "failed",
                        "tool_started" => "running",
                        "tool_finished" => "finished",
                        "tool_call" => "called",
                        _ => match marker {
                            Some("error") => "failed",
                            Some("started") => "running",
                            Some("finished") => "finished",
                            _ => "unknown",
                        },
                    };
                    let arg = rest.split_once("): ").map_or("", |(_, arg)| arg);
                    Self::tool(msg.seq, tool, arg, phase, msg.text.clone())
                }
                "system" | "status" => Self {
                    seq: msg.seq,
                    kind: VoiceEntryKind::SystemNotice,
                    text: msg.text,
                    expanded: false,
                    source: None,
                    cursor: None,
                    group_open: None,
                },
                _ => Self::agent(msg.seq, msg.text),
            }
        };
        entry.source = Some(msg.session_id);
        entry.cursor = Some(cursor);
        entry
    }
}

/// Per-session continuity snapshot preserved across `Cmd+K` switches and live daemon pushes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionContinuity {
    pub session_id: String,
    pub open_tabs: Vec<EditorTab>,
    pub active_tab_index: usize,
    pub split_right_tab: Option<EditorTab>,
    pub open_file: Option<String>,
    pub scroll_offset: usize,
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub steer_draft: String,
    pub live_target: Option<(yunta_domain::id::SessionId, u32)>,
    pub note_drafts: BTreeMap<String, String>,
    pub question_answers: BTreeMap<String, String>,
    pub adjustments: BTreeMap<(DecisionId, OptionId), String>,
    pub opened_places: BTreeMap<DecisionId, BTreeSet<String>>,
    pub worktree_path: Option<PathBuf>,
}

impl SessionContinuity {
    /// Creates an empty session state for `session_id`.
    #[must_use]
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            cursor_line: 1,
            cursor_col: 1,
            ..Self::default()
        }
    }

    /// Returns the currently active center [`EditorTab`], if any.
    #[must_use]
    pub fn active_tab(&self) -> Option<&EditorTab> {
        self.open_tabs.get(self.active_tab_index)
    }

    /// Opens or activates `tab` inside this session's center tab strip.
    pub fn open_or_focus_tab(&mut self, tab: EditorTab) {
        if let TabKind::File { ref path, line } = tab.kind {
            self.open_file = Some(path.clone());
            if let Some(ln) = line {
                self.cursor_line = ln as usize;
            }
        }
        if let Some(idx) = self.open_tabs.iter().position(|t| t.id == tab.id) {
            if let TabKind::File { line: Some(ln), .. } = tab.kind {
                if let Some(existing) = self.open_tabs.get_mut(idx) {
                    if let TabKind::File {
                        line: ref mut existing_line,
                        ..
                    } = existing.kind
                    {
                        *existing_line = Some(ln);
                    }
                }
            }
            self.active_tab_index = idx;
        } else {
            self.open_tabs.push(tab);
            self.active_tab_index = self.open_tabs.len().saturating_sub(1);
        }
    }

    /// Closes the tab at `idx`, clamping `active_tab_index`.
    pub fn close_tab(&mut self, idx: usize) {
        if idx < self.open_tabs.len() {
            self.open_tabs.remove(idx);
            if self.open_tabs.is_empty() {
                self.active_tab_index = 0;
            } else if idx < self.active_tab_index {
                self.active_tab_index -= 1;
            } else if self.active_tab_index >= self.open_tabs.len() {
                self.active_tab_index = self.open_tabs.len() - 1;
            }
        }
    }

    /// Activates the open tab matching `tab_id`, ignoring stale identifiers cleanly.
    pub fn select_tab_by_id(&mut self, tab_id: &str) -> bool {
        if let Some(idx) = self.open_tabs.iter().position(|t| t.id == tab_id) {
            self.active_tab_index = idx;
            true
        } else {
            false
        }
    }
}

/// Active torn-off native window descriptor.
#[derive(Debug, Clone)]
pub struct TornOffTab {
    pub tear_off_id: u64,
    pub session_id: String,
    pub tab: EditorTab,
    pub original_index: usize,
    pub window_handle: Option<AnyWindowHandle>,
}

/// Result of invoking the canonical [`DesktopStore::toggle_tear_off`] path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TearOffToggleOutcome {
    /// Caller should open a new native GPUI tear-off window for this tab.
    Open {
        tear_off_id: u64,
        session_id: String,
        tab: EditorTab,
    },
    /// Existing tear-off window was closed, re-docked, and its armed confirmation disarmed.
    Closed {
        tear_off_id: u64,
        window_handle: Option<AnyWindowHandle>,
    },
    /// No active tab was available to tear off.
    NothingToTearOff,
}

/// Armed Layer 2 confirmation waiting for explicit signed submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmedConfirmation {
    pub run_id: RunId,
    pub decision_id: DecisionId,
    pub option: OptionId,
    /// The engine's words for the option, which the sheet says in place of its id.
    pub label: Option<String>,
    /// What a `grant` option proposes; the amount field starts with its amount.
    pub grant: Option<GrantProposalView>,
    /// The engine's words when it refused this confirmation once sent. Not a gate of this
    /// screen: those are [`ConfirmationBlockReason`].
    pub refusal: Option<String>,
    pub source_window: WindowOrigin,
    pub review_rev: u64,
    pub expected_run_revision: Option<u64>,
    pub daemon_id: String,
    pub armed_at: Instant,
    pub unopened_places: Vec<String>,
    pub unopened_acknowledged: bool,
    pub note_count: usize,
    pub consequence: String,
    pub to_node: Option<String>,
    pub next_round: Option<u32>,
    pub max_rounds: Option<u32>,
    pub next_nodes: Vec<String>,
    pub next_task_count: Option<usize>,
    pub settles_findings: BTreeMap<String, usize>,
    pub note_routing: Vec<NoteDestination>,
    pub answered_questions: usize,
    pub total_questions: usize,
    pub adjustment_text: String,
    pub submitting: bool,
}

/// An option a person pressed while the decision withheld it, waiting for the decision to be
/// read again: the fresh decision opens its confirmation in `source_window` if it offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedOption {
    pub run_id: RunId,
    pub decision_id: DecisionId,
    pub option: OptionId,
    pub source_window: WindowOrigin,
}

/// Armed Layer 2 confirmation waiting for explicit signed submission before `migration.apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmedMigrationConfirmation {
    pub items: Vec<PendingMigrationView>,
    pub include_advisory: bool,
    pub expected_revisions: BTreeMap<String, String>,
    pub source_window: WindowOrigin,
    pub daemon_id: String,
    pub armed_at: Instant,
    pub submitting: bool,
}

/// Returns `true` when `role` is a non-writer role that maps to workstation `ReadOnly` mode.
#[must_use]
pub const fn is_read_only_role(role: Option<Role>) -> bool {
    matches!(
        role,
        Some(Role::Viewer | Role::Worker | Role::BridgeRelay | Role::Deployer)
    )
}

/// Returns a calm workstation read-only notice for any non-writer [`Role`].
#[must_use]
pub fn read_only_role_notice(role: Role) -> Option<String> {
    is_read_only_role(Some(role)).then(|| {
        let label = role_label(role).to_lowercase();
        format!("Read-only role ({label}): mutations are disabled.")
    })
}

pub(crate) fn role_label(role: Role) -> &'static str {
    match role {
        Role::Viewer => "Viewer",
        Role::Worker => "Worker",
        Role::BridgeRelay => "Bridge relay",
        Role::Deployer => "Deployer",
        Role::Runner => "Runner",
        Role::Approver => "Approver",
        Role::Admin => "Admin",
    }
}

/// Exact reason why a Layer 2 confirmation submission was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationBlockReason {
    NotArmed,
    ReadOnlyAccess,
    DecisionClosed,
    OptionNotOffered,
    FocusOutsideDialog,
    WrongSourceWindow,
    KeyRepeatIgnored,
    ArmLockActive,
    UnopenedNotAcknowledged,
    StaleReviewRevision,
    DaemonSwitched,
    AlreadySubmitting,
    UnansweredRequiredQuestions,
}

impl ConfirmationBlockReason {
    /// Concise operator-facing explanation shown inside the Layer 2 sheet when blocked.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NotArmed => "No decision option is armed.",
            Self::ReadOnlyAccess => "Read-only role: signing decisions is disabled.",
            Self::DecisionClosed => "Decision has already been resolved or closed.",
            Self::OptionNotOffered => "Selected option is not offered on this decision menu.",
            Self::FocusOutsideDialog => {
                "Click inside the confirmation dialog before pressing Cmd/Ctrl+Enter."
            }
            Self::WrongSourceWindow => "Confirm from the window where this option was armed.",
            Self::KeyRepeatIgnored => "Release and press Cmd/Ctrl+Enter once to confirm.",
            Self::ArmLockActive => "Safety lock active (400ms) after arming.",
            Self::UnopenedNotAcknowledged => {
                "Review or acknowledge all unopened places before confirming."
            }
            Self::StaleReviewRevision => {
                "Review state changed; re-arm to confirm the latest revision."
            }
            Self::DaemonSwitched => "Active daemon switched; re-arm against the current daemon.",
            Self::AlreadySubmitting => "Submission already in progress.",
            Self::UnansweredRequiredQuestions => "Answer all required questions before proceeding.",
        }
    }
}

/// A field of the Start Run form: the one an input issue names, and the one the focus goes to
/// when a refused start names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum StartField {
    /// The request text, which a request-bound input reads.
    Request,
    Input(String),
}

/// A project can appear in several workspaces on the same daemon. Each has its own
/// Start Run form, including the unscoped destination of a single-project daemon.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct StartDestination {
    pub(crate) daemon: String,
    pub(crate) workspace: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) corrects: Option<RunId>,
}

/// What the Start Run form holds at one destination while the app runs. The report
/// belongs to the visible form only and a return to a draft always checks it again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartDraft {
    /// The workflow name as the person typed or picked it; empty means the first workflow.
    pub workflow: String,
    /// The request text, one text across workflows: as typed while the person is on its field,
    /// trimmed once they leave it.
    pub request: String,
    /// The text of each input, by workflow, then by input: as typed while the person is on its
    /// field, and once they leave it what [`WorkflowInputView::held`] makes of it, so an input
    /// emptied or set to its default holds nothing and shows its default.
    pub inputs: BTreeMap<String, BTreeMap<String, String>>,
    /// Only explicit step bindings, isolated by workflow within this destination.
    pub runners: BTreeMap<String, BTreeMap<String, yunta_domain::id::RunnerName>>,
}

static EMPTY_START_DRAFT: StartDraft = StartDraft {
    workflow: String::new(),
    request: String::new(),
    inputs: BTreeMap::new(),
    runners: BTreeMap::new(),
};

/// Subtle transient banner shown inside the status strip without stealing focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusNotice {
    pub message: String,
    pub is_error: bool,
}

/// What the place of one decision says about it, above its buttons in whichever window holds
/// the decision, the main one or a torn-off one. Not [`StatusNotice`]: a notice is about no
/// decision and shows in the main window's status bar, out of sight of a person reading a
/// torn-off decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionMessage {
    pub decision_id: DecisionId,
    pub words: DecisionWords,
}

/// The words of a [`DecisionMessage`]. Each line shows whole on its own row: a `rebind` that
/// applies a chain of runners says every one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionWords {
    /// What the engine did with an answer: each runner it applied and what it granted, or that
    /// it signed the answer when it applied neither.
    Said(Vec<String>),
    /// Why what the person asked for did not happen: the reason a withheld option gives, or the
    /// engine's words when it refused an answer whose confirmation is no longer open.
    Refused(String),
}

/// Group classification inside the `Cmd+K` Raycast-style palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteGroup {
    Sessions,
    Decisions,
    Views,
    Files,
    Workflows,
    Commands,
}

impl PaletteGroup {
    /// Short section header label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Decisions => "Decisions",
            Self::Views => "Views",
            Self::Files => "Files",
            Self::Workflows => "Workflows",
            Self::Commands => "Commands",
        }
    }
}

/// Action executed when selecting an item in the `Cmd+K` palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteTarget {
    SwitchSession(String),
    OpenDecision {
        run_id: RunId,
        decision_id: DecisionId,
    },
    OpenFactoryView(FactorySection),
    OpenFile(String),
    OpenWorkflow(String),
    RunCommand(PaletteCommand),
}

/// Built-in workstation commands available inside `Cmd+K`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    ToggleLeftDock,
    ToggleRightDock,
    ToggleTerminal,
    ToggleTearOff,
    SplitRight,
    CycleTheme,
    RefreshDaemon,
    ResetZoom,
    SetStateNormal,
    SetStateEmpty,
    SetStateLoading,
    SetStateError,
    SetStateReadOnly,
    SetStateRound3,
    SetStatePolicyOff,
}

/// One ranked match returned by [`DesktopStore::search_palette`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub id: String,
    pub group: PaletteGroup,
    pub title: String,
    pub subtitle: String,
    pub accessory: String,
    pub match_indices: Vec<u32>,
    pub preview_title: String,
    pub preview_lines: Vec<String>,
    pub target: PaletteTarget,
}

/// Shared workstation state entity observed by main and tear-off windows.
pub struct DesktopStore {
    pub theme: DesktopTheme,
    pub last_appearance: gpui::WindowAppearance,
    pub geometry_path: Option<PathBuf>,
    pub main_window_geometry: WindowGeometry,
    pub tearoff_window_geometry: WindowGeometry,
    pub last_project_root: Option<String>,
    pub needs_project_picker: bool,
    pub pending_terminal_launch: Option<TerminalLaunchRequest>,
    pub last_committed_note: Option<(RunId, DecisionId, String, String, u64)>,
    pub committed_note_seq: u64,

    pub active_daemon: DaemonOption,
    pub available_daemons: Vec<DaemonOption>,
    pub connection_state: ConnectionState,
    pub latency_ms: Option<u64>,
    pub daemon_status: Option<DaemonStatusView>,
    pub connected_role: Option<Role>,
    pub maintenance_reason: Option<String>,
    pub migration_plan: Option<MigrationPlanView>,
    pub migration_plan_error: Option<String>,
    /// The Start Run form's last report: a preflight's, or the one a refused start carried.
    pub start_preflight: Option<PreflightReport>,
    start_drafts: BTreeMap<StartDestination, StartDraft>,
    /// The original run pins a correction to its own destination without moving the picker.
    pub(crate) start_correction: Option<RunId>,
    /// What the last `run.preflight` carried, which [`Self::start_preflight`] answers.
    pub start_run_asked: Option<RunRequest>,
    /// The field the focus goes to, with a count that grows each time one is asked for, so a
    /// window moves the focus once per ask. A daemon switch keeps it: a count that started
    /// again could equal the one a window last applied, and that window would move nothing.
    pub start_run_focus: Option<(u64, StartField)>,
    pub start_run_optional_inputs_expanded: bool,
    pub start_run_preflight_loading: bool,
    /// The daemons, by id, a `run.start` of the form waits on. Kept across daemon switches: the
    /// form of each holds still until its answer lands, wherever the person is when it does.
    pub start_runs_in_flight: BTreeSet<String>,
    pub start_run_error: Option<ProtocolError>,
    pub init_preview: Option<ProjectInitView>,
    pub init_preview_loading: bool,
    pub init_submitting: bool,
    pub init_show_yaml: bool,
    pub migration_applying: bool,
    pub operational_state: OperationalState,
    pub status_notice: Option<StatusNotice>,

    pub projects: Vec<ProjectEntry>,
    pub workspace_picker: WorkspacePicker,
    pub workspace_admin: WorkspaceAdminState,
    pub work_inbox: WorkInboxState,
    pub runs: Vec<RunView>,
    pub resume_review: Option<(RunId, u64, std::time::Instant)>,
    pub receipt_details: Option<RunId>,
    pub workflows: Vec<WorkflowSummaryView>,
    pub open_decisions: BTreeMap<RunId, Vec<DecisionSummaryView>>,
    pub loaded_decisions: BTreeMap<DecisionId, DecisionView>,
    pub voice_streams: BTreeMap<RunId, Vec<VoiceEntry>>,
    pub file_trees: BTreeMap<String, Vec<WorktreeFileEntry>>,
    pub cached_file_contents: BTreeMap<String, String>,

    pub sessions: BTreeMap<String, SessionContinuity>,
    pub session_tabs: Vec<String>,
    pub active_session_id: String,

    pub left_dock_open: bool,
    pub left_dock_px: f32,
    pub right_dock_open: bool,
    pub right_dock_px: f32,
    pub bottom_dock_open: bool,
    pub bottom_dock_px: f32,
    pub bottom_dock_maximized: bool,
    pub focused_pane: FocusedPane,

    pub palette_open: bool,
    pub palette_window: Option<WindowOrigin>,
    pub palette_query: String,
    pub palette_selected_index: usize,
    pub palette_actions_open: bool,
    pub daemon_popover_open: bool,
    pub inbox: crate::inbox::Inbox,
    pub context_menu_run: Option<RunId>,

    pub next_tear_off_id: u64,
    pub torn_off_tabs: BTreeMap<u64, TornOffTab>,
    pub review_rev: u64,
    pub armed_confirmation: Option<ArmedConfirmation>,
    pub asked_withheld: Option<AskedOption>,
    pub decision_message: Option<DecisionMessage>,
    pub armed_migration_confirmation: Option<ArmedMigrationConfirmation>,

    pub plan_review_ui: PlanReviewUiState,
    pub pending_plan_jump: Option<(WindowOrigin, DecisionId, PlanPlace, Option<String>)>,
    pub stale_decisions: BTreeSet<DecisionId>,
    pub decision_invalidation_seq: BTreeMap<DecisionId, u64>,
    pub run_mutation_seq: u64,
    deleted_run_seqs: BTreeMap<RunId, u64>,
    created_run_seqs: BTreeMap<RunId, u64>,
    pub health_policy_off: Option<String>,
    pub workflow_editors: BTreeMap<String, WorkflowEditorState>,
    /// Recent names only affect ordering inside this daemon's current catalog.
    pub(crate) recent_workflows: Vec<String>,
    pub config_editors: BTreeMap<ConfigScope, ConfigScopeEditorState>,
    /// The active project layer and drafts kept when the launch target changes.
    pub(crate) config_project: Option<String>,
    project_drafts: BTreeMap<Option<String>, ConfigScopeEditorState>,
    pub config_scope_seq: BTreeMap<ConfigScope, u64>,
    pub active_settings_scope: ConfigScope,
    pub metrics_summary: Option<MetricsSummaryView>,
    pub health_table_mode: bool,
    pub knowledge_sources: Vec<KnowledgeSourceSpec>,
    pub knowledge_hits: Vec<KnowledgeSearchHit>,
    pub knowledge_query: String,
    pub knowledge_error: Option<String>,
    pub learning_proposals: Vec<LearningProposal>,
    pub merge_queue: Option<MergeQueueStatusView>,
    pub initiatives: Vec<InitiativeView>,
    pub initiative_panel: InitiativePanelState,
    pub packs: Vec<PackSummary>,
    pub global_packs: Vec<PackSummary>,
    pub providers: Vec<ProviderStatusView>,
    pub provider_models: Vec<ProviderModelCatalogView>,
    /// The last probe asked for each provider, painted on its card in the Providers view.
    pub provider_probes: BTreeMap<String, ProviderProbe>,
    /// A probe of the chosen run project disappears with its readiness report.
    pub(crate) start_probe: Option<(String, ProviderProbe)>,
    pub work_subtab: WorkSubtab,
    pub work_status_filter: Option<RunStatus>,
}

/// Where the probe of one provider stands in the Providers view.
///
/// Not the provider's status: the status lists what stops a launch; the probe also proves each step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderProbe {
    Running,
    Answered(Box<ProviderProbeResult>),
    Failed(String),
}

impl DesktopStore {
    /// Initializes a fresh workstation store from `active_daemon`, `available_daemons`,
    /// persisted `geometry`, and optional `geometry_path`.
    #[must_use]
    pub fn new(
        active_daemon: DaemonOption,
        available_daemons: Vec<DaemonOption>,
        geometry: PersistedWorkspaceGeometry,
        geometry_path: Option<PathBuf>,
    ) -> Self {
        let geom = geometry.sanitized();
        let is_preview = active_daemon.is_preview;
        let is_unconfigured = active_daemon.is_unconfigured();
        let theme = DesktopTheme::new(geom.theme_mode, gpui::WindowAppearance::Dark, geom.zoom);

        let mut store = Self {
            theme,
            last_appearance: gpui::WindowAppearance::Dark,
            geometry_path,
            main_window_geometry: geom.main_window,
            tearoff_window_geometry: geom.tearoff_window,
            last_project_root: geom.last_project_root.clone(),
            needs_project_picker: false,
            pending_terminal_launch: None,
            last_committed_note: None,
            committed_note_seq: 0,
            active_daemon,
            available_daemons,
            connection_state: if is_preview {
                ConnectionState::Preview
            } else if is_unconfigured {
                ConnectionState::Disconnected("No remote server configured".to_string())
            } else {
                ConnectionState::Connecting
            },
            latency_ms: if is_preview { Some(1) } else { None },
            daemon_status: None,
            connected_role: None,
            maintenance_reason: None,
            migration_plan: None,
            migration_plan_error: None,
            start_preflight: None,
            start_drafts: BTreeMap::new(),
            start_correction: None,
            start_run_asked: None,
            start_run_focus: None,
            start_run_optional_inputs_expanded: false,
            start_run_preflight_loading: false,
            start_runs_in_flight: BTreeSet::new(),
            start_run_error: None,
            init_preview: None,
            init_preview_loading: false,
            init_submitting: false,
            init_show_yaml: false,
            migration_applying: false,
            operational_state: if is_preview || is_unconfigured {
                OperationalState::Normal
            } else {
                OperationalState::Loading
            },
            status_notice: None,
            projects: Vec::new(),
            workspace_picker: WorkspacePicker::default(),
            workspace_admin: WorkspaceAdminState::default(),
            work_inbox: WorkInboxState::default(),
            runs: Vec::new(),
            resume_review: None,
            receipt_details: None,
            workflows: Vec::new(),
            open_decisions: BTreeMap::new(),
            loaded_decisions: BTreeMap::new(),
            voice_streams: BTreeMap::new(),
            file_trees: BTreeMap::new(),
            cached_file_contents: BTreeMap::new(),
            sessions: BTreeMap::new(),
            session_tabs: Vec::new(),
            active_session_id: OVERVIEW_SESSION_ID.to_string(),
            left_dock_open: geom.left_dock_open,
            left_dock_px: geom.left_dock_px,
            right_dock_open: geom.right_dock_open,
            right_dock_px: geom.right_dock_px,
            bottom_dock_open: geom.bottom_dock_open,
            bottom_dock_px: geom.bottom_dock_px,
            bottom_dock_maximized: false,
            focused_pane: FocusedPane::Center,
            palette_open: false,
            palette_window: None,
            palette_query: String::new(),
            palette_selected_index: 0,
            palette_actions_open: false,
            daemon_popover_open: false,
            inbox: Default::default(),
            context_menu_run: None,
            next_tear_off_id: 1,
            torn_off_tabs: BTreeMap::new(),
            review_rev: 1,
            armed_confirmation: None,
            asked_withheld: None,
            decision_message: None,
            armed_migration_confirmation: None,
            plan_review_ui: PlanReviewUiState::default(),
            pending_plan_jump: None,
            stale_decisions: BTreeSet::new(),
            decision_invalidation_seq: BTreeMap::new(),
            run_mutation_seq: 0,
            deleted_run_seqs: BTreeMap::new(),
            created_run_seqs: BTreeMap::new(),
            health_policy_off: None,
            workflow_editors: BTreeMap::new(),
            recent_workflows: Vec::new(),
            config_editors: BTreeMap::new(),
            config_project: None,
            project_drafts: BTreeMap::new(),
            config_scope_seq: BTreeMap::new(),
            active_settings_scope: ConfigScope::Project,
            metrics_summary: None,
            health_table_mode: false,
            knowledge_sources: Vec::new(),
            knowledge_hits: Vec::new(),
            knowledge_query: String::new(),
            knowledge_error: None,
            learning_proposals: Vec::new(),
            merge_queue: None,
            initiatives: Vec::new(),
            initiative_panel: InitiativePanelState::default(),
            packs: Vec::new(),
            global_packs: Vec::new(),
            providers: Vec::new(),
            provider_models: Vec::new(),
            provider_probes: BTreeMap::new(),
            start_probe: None,
            work_subtab: WorkSubtab::MergeQueue,
            work_status_filter: None,
        };

        store.sessions.insert(
            OVERVIEW_SESSION_ID.to_string(),
            SessionContinuity::new(OVERVIEW_SESSION_ID),
        );

        for saved_id in &geom.open_sessions {
            if !saved_id.trim().is_empty()
                && saved_id != OVERVIEW_SESSION_ID
                && !store.session_tabs.iter().any(|s| s == saved_id)
            {
                store.session_tabs.push(saved_id.clone());
                store
                    .sessions
                    .entry(saved_id.clone())
                    .or_insert_with(|| SessionContinuity::new(saved_id.clone()));
            }
        }
        if let Some(ref active) = geom.active_session {
            if !active.trim().is_empty()
                && (active == OVERVIEW_SESSION_ID || store.session_tabs.iter().any(|s| s == active))
            {
                store.active_session_id = active.clone();
            }
        }

        if is_preview {
            store.load_preview_dataset();
        }
        store
    }

    /// Populates offline seeded preview data when running with `--preview`.
    pub fn load_preview_dataset(&mut self) {
        let data = build_preview_dataset();
        self.projects = data.projects;
        self.workspace_picker = WorkspacePicker {
            can_manage: true,
            access_checks_enabled: Some(true),
            items: data.workspaces.clone(),
            ..Default::default()
        };
        let managed_org_ids: Vec<String> =
            data.organizations.iter().map(|o| o.id.clone()).collect();
        self.workspace_admin = WorkspaceAdminState {
            organizations: data.organizations,
            can_manage_organizations: true,
            can_create_organizations: true,
            managed_organization_ids: managed_org_ids,
            organizations_loaded: true,
            organizations_supported: true,
            teams: data.teams,
            can_manage_teams: true,
            teams_supported: true,
            workspaces: data.workspaces,
            can_manage_workspaces: true,
            workspace_workflows: data.workspace_workflows,
            ..Default::default()
        };
        self.work_inbox = WorkInboxState {
            selected_id: data.work_items.first().map(|item| item.id.clone()),
            selected_detail: data.work_items.first().cloned(),
            items: data.work_items,
            ..Default::default()
        };
        self.initiative_panel = InitiativePanelState::default();
        self.workflows = data.workflows;
        self.loaded_decisions = data.decisions;
        self.voice_streams = data.voice;
        self.file_trees = data.files;
        self.cached_file_contents = data.file_contents;
        self.workflow_editors = data
            .workflow_sources
            .into_iter()
            .map(|src| (src.name.clone(), WorkflowEditorState::from_source_view(src)))
            .collect();
        self.config_editors = data
            .config_sources
            .into_iter()
            .map(|(scope, src)| (scope, ConfigScopeEditorState::from_source_view(scope, src)))
            .collect();
        for scope in [
            ConfigScope::Person,
            ConfigScope::Project,
            ConfigScope::Organization,
        ] {
            self.bump_config_scope_seq(scope);
        }
        self.metrics_summary = Some(data.metrics_summary);
        self.knowledge_sources = data.knowledge_sources;
        self.learning_proposals = data.learning_proposals;
        self.merge_queue = Some(data.merge_queue);
        self.initiatives = data.initiatives;
        self.packs = data.packs;
        self.providers = data.providers;
        self.provider_models = data.provider_models;
        self.connected_role = Some(Role::Admin);
        self.maintenance_reason = None;
        self.migration_plan = Some(data.migration_plan);
        self.migration_plan_error = None;
        self.start_draft_mut().workflow = self
            .workflows
            .first()
            .map(|w| w.name.clone())
            .unwrap_or_default();
        self.apply_runs_snapshot(data.runs);
        self.connection_state = ConnectionState::Preview;
        self.operational_state = OperationalState::Normal;
    }

    /// Advances and returns the monotonic edit/load sequence for `scope`.
    pub fn bump_config_scope_seq(&mut self, scope: ConfigScope) -> u64 {
        let entry = self.config_scope_seq.entry(scope).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Returns the current monotonic edit/load sequence for `scope`.
    #[must_use]
    pub fn config_scope_seq(&self, scope: ConfigScope) -> u64 {
        self.config_scope_seq.get(&scope).copied().unwrap_or(0)
    }

    /// Project settings follow the current launch target. Personal settings are host-wide.
    pub(crate) fn config_target(&self, scope: ConfigScope) -> Option<String> {
        (scope == ConfigScope::Project)
            .then(|| self.config_project.clone())
            .flatten()
    }

    pub(crate) fn sync_config_project(&mut self) {
        let project = self.start_destination().project;
        if project == self.config_project || self.active_daemon.is_preview {
            return;
        }
        self.bump_config_scope_seq(ConfigScope::Project);
        if let Some(editor) = self.config_editors.remove(&ConfigScope::Project) {
            if editor.is_dirty() || editor.saving || editor.conflict_notice.is_some() {
                self.project_drafts
                    .insert(self.config_project.take(), editor);
            }
        }
        if let Some(editor) = self.project_drafts.remove(&project) {
            self.config_editors.insert(ConfigScope::Project, editor);
        }
        self.config_project = project;
    }

    /// A completed save still belongs to its own project after a workspace switch.
    pub(crate) fn saving_editor(
        &mut self,
        scope: ConfigScope,
        project: &Option<String>,
    ) -> Option<&mut ConfigScopeEditorState> {
        if scope == ConfigScope::Project && &self.config_project != project {
            self.project_drafts.get_mut(project)
        } else {
            self.config_editors.get_mut(&scope)
        }
    }

    /// Applies an interactive draft edit to `scope`, advancing its per-scope sequence so
    /// any in-flight `config.get` refresh cannot overwrite edits started after dispatch.
    pub fn edit_config_draft(&mut self, scope: ConfigScope, text: String) -> bool {
        let updated = if let Some(ed) = self.config_editors.get_mut(&scope) {
            if !ed.read_only {
                ed.fields = scope.form(&text, &[]);
                ed.preview_error = None;
                ed.draft_source = text;
                true
            } else {
                false
            }
        } else {
            false
        };
        if updated {
            self.bump_config_scope_seq(scope);
        }
        updated
    }

    /// Returns `true` when the active session is constrained to read-only access.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        matches!(self.operational_state, OperationalState::ReadOnly(_))
            || is_read_only_role(self.connected_role)
    }

    /// Returns `true` when the connected actor holds `Role::Admin` and is not in read-only mode.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        !self.is_read_only() && matches!(self.connected_role, Some(Role::Admin))
    }

    /// Existing runs use grants for their recorded project across all workspaces.
    /// A picker change only affects new launches. An unscoped daemon administrator
    /// can also act on projects outside the catalog.
    pub(crate) fn project_allows(&self, id: &RunId, required: Access) -> bool {
        let picker = &self.workspace_picker;
        if picker.access_checks_enabled != Some(true) || (self.is_admin() && picker.can_manage) {
            return true;
        }
        let Some(run) = self.runs.iter().find(|r| &r.id == id) else {
            return false;
        };
        let project = run
            .target
            .as_ref()
            .map(|target| &target.project_id)
            .or(run.project.as_ref());
        project.is_some_and(|project| {
            picker.items.iter().any(|workspace| {
                effective_project_access(workspace, project)
                    .is_some_and(|access| access >= required)
            })
        })
    }

    /// The session and run controls share the same role and project grants.
    pub fn can_control_run(&self, id: &RunId) -> bool {
        !self.is_read_only()
            && self
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::RunResume))
            && self.project_allows(id, Access::Run)
    }

    /// Deleting a run also requires administrative access.
    pub fn can_delete_run(&self, id: &RunId) -> bool {
        self.is_admin() && self.project_allows(id, Access::Approve)
    }

    /// New run opens the picker even when the selected workspace needs a project
    /// or a different destination is the only one with run access.
    pub fn can_open_start_form(&self) -> bool {
        !self.is_read_only()
            && self.maintenance_reason.is_none()
            && self
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::RunStart))
            && (self.workspace_picker.access_checks_enabled != Some(true)
                || (self.is_admin() && self.workspace_picker.can_manage)
                || self.workspace_picker.items.iter().any(|workspace| {
                    crate::workspaces_model::max_effective_project_access(workspace)
                        .is_some_and(|grant| grant >= Access::Run)
                }))
    }

    /// Returns `true` when the active session can invoke `run.preflight` and `run.start`.
    #[must_use]
    pub fn can_start_run(&self) -> bool {
        self.can_open_start_form()
            && self.start_target_allows_run()
            && self.workspace_picker.draft.is_none()
    }

    /// Returns `true` when the active actor can edit and save `scope` via `config.save`.
    #[must_use]
    pub fn can_edit_config(&self, scope: ConfigScope) -> bool {
        scope != ConfigScope::Organization
            && (scope != ConfigScope::Project
                || self.active_daemon.is_preview
                || self.config_project_available())
            && !(scope == ConfigScope::Person && self.active_daemon.is_remote)
            && self.maintenance_reason.is_none()
            && self.is_admin()
    }

    pub(crate) fn config_project_available(&self) -> bool {
        let target = self.start_destination();
        target.project == self.config_project
            && (target.workspace.is_none() || target.project.is_some())
            && (self.start_correction.is_none() || self.correction_source().is_some())
    }

    /// A project-specific launch does not change the source open in the workflow editor.
    pub fn start_workflows(&self) -> &[WorkflowSummaryView] {
        if self.start_correction.is_some() {
            &[]
        } else if self.workspace_picker.selected.is_some() && !self.active_daemon.is_preview {
            &self.workspace_picker.workflows
        } else {
            &self.workflows
        }
    }

    /// Resolves the workflow name targeted by the Start Run preflight and launch form.
    #[must_use]
    pub fn effective_start_workflow(&self) -> String {
        if let Some(source) = self.correction_source() {
            return source.workflow.clone();
        }
        let trimmed = self.start_draft().workflow.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        self.start_workflows()
            .first()
            .map(|w| w.name.clone())
            .unwrap_or_default()
    }

    /// The inputs `workflow` declares, as its last report gives them.
    #[must_use]
    pub fn start_declared_inputs(&self, workflow: &str) -> &[WorkflowInputView] {
        self.start_preflight
            .as_ref()
            .filter(|report| report.workflow == workflow)
            .map_or(&[], |report| report.inputs.as_slice())
    }

    pub(crate) fn correction_source(&self) -> Option<&RunView> {
        let id = self.start_correction.as_ref()?;
        self.runs.iter().find(|run| run.id == *id)
    }

    /// A new run needs launch access in the recorded workspace itself, even when
    /// another workspace grants control over an existing run of the same project.
    pub fn can_prepare_correction(&self, source: &RunView) -> bool {
        if source.status != RunStatus::Stopped
            || !self.can_control_run(&source.id)
            || self.active_daemon.is_preview
            || self.workspace_picker.draft.is_some()
        {
            return false;
        }
        match &source.target {
            Some(target) => target.workspace.as_ref().is_none_or(|workspace| {
                self.workspace_picker
                    .items
                    .iter()
                    .find(|w| w.id == *workspace)
                    .and_then(|w| effective_project_access(w, &target.project_id))
                    .is_some_and(|grant| grant >= Access::Run)
            }),
            None => source.project.is_some(),
        }
    }

    pub(crate) fn start_target_allows_run(&self) -> bool {
        if self.start_correction.is_some() {
            self.correction_source()
                .is_some_and(|source| self.can_prepare_correction(source))
        } else if self.workspace_picker.selected.is_none()
            && self.workspace_picker.access_checks_enabled == Some(true)
            && !(self.is_admin() && self.workspace_picker.can_manage)
        {
            // The daemon can infer a destination only for one runnable project
            // in one workspace. A shared project still needs a workspace choice.
            self.workspace_picker
                .items
                .iter()
                .flat_map(|workspace| {
                    workspace.projects.iter().filter(move |project| {
                        effective_project_access(workspace, project)
                            .is_some_and(|grant| grant >= Access::Run)
                    })
                })
                .take(2)
                .count()
                == 1
        } else {
            self.workspace_picker.allows_run()
        }
    }

    pub(crate) fn start_destination(&self) -> StartDestination {
        let (workspace, project) = if self.start_correction.is_some() {
            let source = self.correction_source();
            let target = source.and_then(|run| run.target.as_ref());
            (
                target.and_then(|target| target.workspace.clone()),
                target
                    .map(|target| target.project_id.clone())
                    .or_else(|| source.and_then(|run| run.project.clone())),
            )
        } else {
            (
                self.workspace_picker.selected.clone(),
                self.workspace_picker.project.clone(),
            )
        };
        StartDestination {
            daemon: self.active_daemon.id.clone(),
            workspace,
            project,
            corrects: self.start_correction.clone(),
        }
    }

    /// What the Start Run form holds for the current workspace and project.
    #[must_use]
    pub fn start_draft(&self) -> &StartDraft {
        self.start_drafts
            .get(&self.start_destination())
            .unwrap_or(&EMPTY_START_DRAFT)
    }

    pub fn start_draft_mut(&mut self) -> &mut StartDraft {
        self.start_drafts
            .entry(self.start_destination())
            .or_default()
    }

    /// Whether a `run.start` the form sent on the active daemon waits for its answer. The form
    /// then holds still: it takes no text, no choice and no workflow switch, and sends no check,
    /// so the answer that lands is for what the form holds.
    #[must_use]
    pub fn start_in_flight(&self) -> bool {
        self.start_runs_in_flight.contains(&self.active_daemon.id)
    }

    /// Whether the form takes an edit: the role may start a run, and no start of the form is in
    /// flight on the active daemon.
    #[must_use]
    pub fn start_form_takes_edits(&self) -> bool {
        self.can_start_run() && !self.start_in_flight()
    }

    /// The text `input` of `workflow` shows: what the person typed, while they are on the
    /// field, and once they leave it the text the form holds; else the workflow's default. Not
    /// read through [`WorkflowInputView::held`]: a field showing that while the person types
    /// would rewrite itself under their keys.
    #[must_use]
    pub fn start_shown<'a>(&'a self, workflow: &str, input: &'a WorkflowInputView) -> &'a str {
        self.start_draft()
            .inputs
            .get(workflow)
            .and_then(|texts| texts.get(&input.name))
            .or(input.default.as_ref())
            .map_or("", String::as_str)
    }

    /// What the form holds for `text` in `field` of `workflow` once the person leaves it: what
    /// [`WorkflowInputView::held`] makes of it, and the trimmed text for the request, which has
    /// no default, or for an input whose default the form does not know.
    fn start_held_text<'a>(
        &self,
        workflow: &str,
        field: &StartField,
        text: &'a str,
    ) -> Option<&'a str> {
        let declared = match field {
            StartField::Request => None,
            StartField::Input(name) => self
                .start_declared_inputs(workflow)
                .iter()
                .find(|inp| &inp.name == name),
        };
        match declared {
            Some(input) => input.held(text),
            None => Some(text.trim()).filter(|trimmed| !trimmed.is_empty()),
        }
    }

    /// The person types into `field` of `workflow`: the draft keeps the text as it stands,
    /// spaces and all, until the person leaves the field. Nothing while a start is in flight.
    pub fn type_start_text(&mut self, workflow: &str, field: &StartField, text: String) {
        if self.start_in_flight() {
            return;
        }
        let draft = self.start_draft_mut();
        match field {
            StartField::Request => draft.request = text,
            StartField::Input(name) => {
                draft
                    .inputs
                    .entry(workflow.to_string())
                    .or_default()
                    .insert(name.clone(), text);
            }
        }
    }

    /// The person leaves `field` of `workflow`: the draft keeps what the form holds for its
    /// text, so a text empty after trimming, or equal to the input's default, holds nothing
    /// and the field shows its default again. Nothing while a start is in flight.
    pub fn leave_start_field(&mut self, workflow: &str, field: &StartField) {
        if self.start_in_flight() {
            return;
        }
        let draft = self.start_draft();
        let text = match field {
            StartField::Request => Some(draft.request.as_str()),
            StartField::Input(name) => draft
                .inputs
                .get(workflow)
                .and_then(|texts| texts.get(name))
                .map(String::as_str),
        };
        let Some(text) = text else {
            return;
        };
        let held = self
            .start_held_text(workflow, field, text)
            .map(str::to_string);
        let draft = self.start_draft_mut();
        match field {
            StartField::Request => draft.request = held.unwrap_or_default(),
            StartField::Input(name) => {
                let texts = draft.inputs.entry(workflow.to_string()).or_default();
                match held {
                    Some(held) => texts.insert(name.clone(), held),
                    None => texts.remove(name),
                };
                if texts.is_empty() {
                    draft.inputs.remove(workflow);
                    draft.runners.remove(workflow);
                }
            }
        }
    }

    /// The person leaves every field of the form at once: each text the draft keeps for the
    /// workflow the form shows becomes what the form holds for it. Not the blur of one field,
    /// which reaches the daemon the window is on when it lands, so a field left by switching
    /// daemon gets its blur on the daemon switched to.
    pub fn leave_start_fields(&mut self) {
        let workflow = self.effective_start_workflow();
        let inputs: Vec<String> = self
            .start_draft()
            .inputs
            .get(&workflow)
            .map(|texts| texts.keys().cloned().collect())
            .unwrap_or_default();
        self.leave_start_field(&workflow, &StartField::Request);
        for input in inputs {
            self.leave_start_field(&workflow, &StartField::Input(input));
        }
    }

    /// The person picks `value` of the choice `input`: typing it and leaving the field at once.
    pub fn choose_start_value(&mut self, workflow: &str, input: &str, value: String) {
        let field = StartField::Input(input.to_string());
        self.type_start_text(workflow, &field, value);
        self.leave_start_field(workflow, &field);
    }

    /// A successful start clears only the request and workflow inputs that it used,
    /// even if the person switches destinations before the answer arrives.
    pub(crate) fn clear_started_start_draft(
        &mut self,
        destination: &StartDestination,
        workflow: &str,
    ) {
        if let Some(draft) = self.start_drafts.get_mut(destination) {
            draft.request.clear();
            draft.inputs.remove(workflow);
        }
    }

    /// What the form sends for `workflow`, the same in `run.preflight` and `run.start`: the
    /// request text and each input text, as the form holds them once their fields are left,
    /// so an edit still being typed reads as leaving its field holds it. An untouched default,
    /// or a text equal to it, is never in it: the engine applies the default as the workflow
    /// wrote it.
    #[must_use]
    pub fn start_run_request_for(&self, workflow: &str) -> RunRequest {
        let draft = self.start_draft();
        let destination = self.start_destination();
        RunRequest {
            workspace: destination.workspace,
            project: destination.project,
            workflow: workflow.to_string(),
            request: self
                .start_held_text(workflow, &StartField::Request, &draft.request)
                .map(str::to_string),
            runners: draft.runners.get(workflow).cloned().unwrap_or_default(),
            inputs: draft
                .inputs
                .get(workflow)
                .into_iter()
                .flatten()
                .filter_map(|(name, text)| {
                    let field = StartField::Input(name.clone());
                    let held = self.start_held_text(workflow, &field, text)?;
                    Some((name.clone(), held.to_string()))
                })
                .collect(),
            ..RunRequest::default()
        }
    }

    /// A checked choice applies only to the eligible paths visible in that plan.
    /// Reset still works when the workflow loses a step or a provider.
    pub(crate) fn choose_start_runner(
        &mut self,
        asked: &RunRequest,
        path: Option<&str>,
        runner: Option<&str>,
    ) -> bool {
        if !self.start_form_takes_edits()
            || self.start_run_preflight_loading
            || self.effective_start_workflow() != asked.workflow
            || self.start_run_request_for(&asked.workflow) != *asked
        {
            return false;
        }
        let mut next = asked.runners.clone();
        if let Some(name) = runner {
            let Some(report) = self
                .start_settled_report()
                .filter(|r| self.start_target_matches(r))
            else {
                return false;
            };
            if self.start_run_asked.as_ref() != Some(asked)
                || !report
                    .execution
                    .choices
                    .iter()
                    .any(|r| r.name == name && r.blocked.is_none())
                || (path.is_none() && report.execution.truncated)
            {
                return false;
            }
            let Ok(name) = yunta_domain::id::RunnerName::parse(name) else {
                return false;
            };
            for step in &report.execution.steps {
                if step.locked.is_none()
                    && step.path != "*"
                    && step.path != "default"
                    && !step.path.is_empty()
                    && path.is_none_or(|p| p == step.path)
                {
                    next.insert(step.path.clone(), name.clone());
                }
            }
        } else if let Some(path) = path {
            next.remove(path);
        } else {
            next.clear();
        }
        if next == asked.runners {
            return false;
        }
        let overrides = &mut self.start_draft_mut().runners;
        if next.is_empty() {
            overrides.remove(&asked.workflow);
        } else {
            overrides.insert(asked.workflow.clone(), next);
        }
        self.start_run_asked = None;
        true
    }

    /// The report the form paints: its last one, while no `run.preflight` is in flight, for the
    /// workflow the form shows.
    #[must_use]
    pub fn start_settled_report(&self) -> Option<&PreflightReport> {
        let workflow = self.effective_start_workflow();
        self.start_preflight
            .as_ref()
            .filter(|report| !self.start_run_preflight_loading && report.workflow == workflow)
    }

    /// The field `issue` names, when it is an input issue for a field of the form: the request
    /// text for a request-bound input.
    #[must_use]
    pub fn start_issue_field(&self, workflow: &str, issue: &PreflightIssue) -> Option<StartField> {
        let (PreflightIssueKind::InputMissing { input }
        | PreflightIssueKind::InputInvalid { input, .. }) = &issue.kind
        else {
            return None;
        };
        let declared = self
            .start_declared_inputs(workflow)
            .iter()
            .find(|inp| &inp.name == input);
        match declared {
            Some(inp) if inp.is_request => Some(StartField::Request),
            Some(_) => Some(StartField::Input(input.clone())),
            None => (input == "request").then_some(StartField::Request),
        }
    }

    /// A registration can point to a different repository between a stopped run
    /// and a correction. Compare the fresh identity before offering a launch.
    pub(crate) fn start_target_matches(&self, report: &PreflightReport) -> bool {
        let original = self.correction_source().and_then(|run| run.target.as_ref());
        let Some(target) = &report.target else {
            return original.is_none();
        };
        let destination = self.start_destination();
        destination
            .project
            .as_ref()
            .is_none_or(|id| id == &target.project_id)
            && (destination.workspace.is_none() || destination.workspace == target.workspace)
            && original.is_none_or(|source| source.repository_id == target.repository_id)
    }

    /// Whether Start is offered: the form may start a run, nothing is in flight, and the last
    /// report, which answers what the form holds now, has no issue.
    #[must_use]
    pub fn start_offered(&self) -> bool {
        let workflow = self.effective_start_workflow();
        self.can_start_run()
            && !workflow.is_empty()
            && !self.start_in_flight()
            && self
                .start_settled_report()
                .is_some_and(|report| report.ok() && self.start_target_matches(report))
            && self.start_run_asked.as_ref() == Some(&self.start_run_request_for(&workflow))
    }

    /// Takes `report` as the form's report, a preflight's or a refused start's, so each issue
    /// paints where it belongs. Returns whether the report asks for the project's
    /// initialization preview, which an Admin sees beside the issue.
    pub fn take_start_report(&mut self, report: PreflightReport) -> bool {
        let needs_init = report.issues.iter().any(|issue| {
            matches!(issue.kind, PreflightIssueKind::ProjectNotInitialized)
                || matches!(issue.remediation, Some(RemediationAction::InitProject))
        });
        if report.ok() {
            self.start_run_error = None;
        }
        self.start_preflight = Some(report);
        needs_init && self.is_admin() && self.init_preview.is_none()
    }

    /// Asks the window to move the focus to the first field an issue of the form's report
    /// names, as a refused start does.
    pub fn focus_first_start_issue(&mut self) {
        let workflow = self.effective_start_workflow();
        let field = self.start_preflight.as_ref().and_then(|report| {
            report
                .issues
                .iter()
                .find_map(|issue| self.start_issue_field(&workflow, issue))
        });
        if let Some(field) = field {
            let count = self.start_run_focus.as_ref().map_or(0, |(count, _)| *count);
            self.start_run_focus = Some((count.wrapping_add(1), field));
        }
    }

    /// Returns any pending advisory `ConfigYaml` migration items targeting `scope`.
    #[must_use]
    pub fn pending_config_migrations_for_scope(
        &self,
        scope: ConfigScope,
    ) -> Vec<PendingMigrationView> {
        let prefix = match scope {
            ConfigScope::Project => "config.project.",
            ConfigScope::Person if !self.active_daemon.is_remote => "config.person.",
            ConfigScope::Person | ConfigScope::Organization => return Vec::new(),
        };
        self.migration_plan
            .as_ref()
            .map(|plan| {
                plan.items
                    .iter()
                    .filter(|item| {
                        item.domain == MigrationDomain::ConfigYaml
                            && item.severity == MigrationSeverity::Advisory
                            && item.id.starts_with(prefix)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Replaces `migration_plan` and disarms any Layer 2 migration confirmation whose armed
    /// items no longer match the refreshed plan verbatim.
    pub fn apply_migration_plan(&mut self, plan: Option<MigrationPlanView>) {
        if let Some(ref next_plan) = plan {
            if let Some(ref armed) = self.armed_migration_confirmation {
                let still_matches = armed
                    .items
                    .iter()
                    .all(|armed_item| next_plan.items.iter().any(|fresh| fresh == armed_item));
                if !still_matches {
                    self.armed_migration_confirmation = None;
                }
            }
            self.migration_plan_error = None;
        } else {
            self.armed_migration_confirmation = None;
        }
        self.migration_plan = plan;
    }

    /// Clears a `migration_required` start error once the daemon returns to Ready mode, so an
    /// open background `Start Run` tab asks again instead of showing a stale maintenance prompt.
    pub fn clear_stale_maintenance_start_state(&mut self) {
        if self
            .start_run_error
            .as_ref()
            .and_then(|err| err.rule.as_deref())
            == Some("migration_required")
        {
            self.start_run_error = None;
        }
    }

    /// Exports current layout and bounds for atomic persistence.
    #[must_use]
    pub fn snapshot_geometry(&self) -> PersistedWorkspaceGeometry {
        PersistedWorkspaceGeometry {
            main_window: self.main_window_geometry,
            tearoff_window: self.tearoff_window_geometry,
            left_dock_open: self.left_dock_open,
            left_dock_px: self.left_dock_px,
            right_dock_open: self.right_dock_open,
            right_dock_px: self.right_dock_px,
            bottom_dock_open: self.bottom_dock_open,
            bottom_dock_px: self.bottom_dock_px,
            zoom: self.theme.zoom,
            theme_mode: self.theme.mode,
            open_sessions: self.session_tabs.clone(),
            active_session: Some(self.active_session_id.clone()),
            last_project_root: self.last_project_root.clone(),
        }
    }

    /// Persists geometry to disk when `geometry_path` is configured (best-effort).
    pub fn persist_geometry(&self) {
        if let Some(ref path) = self.geometry_path {
            let snap = self.snapshot_geometry();
            // best-effort: persisting geometry must never block or fail UI interaction.
            let _ = crate::geometry::save_workspace_geometry(path, &snap);
        }
    }

    /// Decisions this actor can resolve and distinct stops they can resume.
    #[must_use]
    pub fn pending_decision_count(&self) -> usize {
        self.attention().len()
    }

    /// Lists all currently open `(RunId, DecisionSummaryView)` pairs in deterministic order.
    #[must_use]
    pub fn all_open_decisions(&self) -> Vec<(RunId, DecisionSummaryView)> {
        let mut out = Vec::new();
        for (run_id, list) in &self.open_decisions {
            for d in list {
                if d.open {
                    out.push((run_id.clone(), d.clone()));
                }
            }
        }
        out.sort_by(|(_, a), (_, b)| {
            (a.expires_at.is_none(), a.expires_at, &a.id).cmp(&(
                b.expires_at.is_none(),
                b.expires_at,
                &b.id,
            ))
        });
        out.dedup_by(|a, b| a.0 == b.0 && a.1.id == b.1.id);
        out
    }

    /// Returns the active session's continuity state.
    #[must_use]
    pub fn active_session(&self) -> Option<&SessionContinuity> {
        self.sessions.get(&self.active_session_id)
    }

    /// Returns a mutable reference to the active session's continuity state.
    pub fn active_session_mut(&mut self) -> &mut SessionContinuity {
        let key = self.active_session_id.clone();
        self.sessions
            .entry(key.clone())
            .or_insert_with(|| SessionContinuity::new(key))
    }

    /// Returns the currently active [`RunView`], if the active session tracks a run.
    #[must_use]
    pub fn active_run(&self) -> Option<&RunView> {
        self.runs
            .iter()
            .find(|r| r.id.as_str() == self.active_session_id.as_str())
    }

    /// Returns the local git worktree path for `run_id` explicitly (safe in tear-off windows).
    #[must_use]
    pub fn local_worktree_for_run(&self, run_id: &RunId) -> Option<PathBuf> {
        if self.active_daemon.is_remote {
            return None;
        }
        if let Some(run) = self.runs.iter().find(|r| &r.id == run_id) {
            if let Some(tree) = run.trees.first() {
                let p = PathBuf::from(&tree.path);
                if p.is_dir() {
                    return Some(p);
                }
            }
            if let Some(ref proj_name) = run.project {
                if let Some(proj) = self
                    .projects
                    .iter()
                    .find(|p| &p.name == proj_name || &p.path == proj_name)
                {
                    let p = PathBuf::from(&proj.path);
                    if p.is_dir() {
                        return Some(p);
                    }
                }
            }
        }
        if let Some(session) = self.sessions.get(run_id.as_str()) {
            if let Some(ref p) = session.worktree_path {
                if p.is_dir() {
                    return Some(p.clone());
                }
            }
        }
        if let Some(project) = self.projects.first() {
            let p = PathBuf::from(&project.path);
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    /// Returns the local git worktree path of the active run when connected locally.
    #[must_use]
    pub fn active_local_worktree(&self) -> Option<PathBuf> {
        if self.active_daemon.is_remote {
            return None;
        }
        if let Some(run) = self.active_run() {
            return self.local_worktree_for_run(&run.id);
        }
        if let Some(session) = self.active_session() {
            if let Some(ref p) = session.worktree_path {
                if p.is_dir() {
                    return Some(p.clone());
                }
            }
        }
        if let Some(project) = self.projects.first() {
            let p = PathBuf::from(&project.path);
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    /// Records the last opened local project root (ignoring `/`) and persists geometry.
    pub fn record_last_project_root(&mut self, root: &Path) {
        if root == Path::new("/") || !root.is_dir() {
            return;
        }
        let next = root.to_string_lossy().into_owned();
        self.needs_project_picker = false;
        if self.last_project_root.as_deref() != Some(next.as_str()) {
            self.last_project_root = Some(next);
            self.persist_geometry();
        }
    }

    /// Switches active session to `session_id`, preserving all state of the outgoing
    /// session (open tabs, open file, scroll, cursor, drafts) and restoring the target's state.
    pub fn switch_session(&mut self, session_id: &str) {
        if !self.sessions.contains_key(session_id) {
            let mut session = SessionContinuity::new(session_id);
            if let Some(run) = self.runs.iter().find(|r| r.id.as_str() == session_id) {
                populate_default_session_tabs(&mut session, run);
            }
            self.sessions.insert(session_id.to_string(), session);
        }
        if !self.session_tabs.iter().any(|s| s == session_id) {
            self.session_tabs.push(session_id.to_string());
        }
        if self.active_session_id != session_id {
            self.resume_review = None;
            self.receipt_details = None;
        }
        self.active_session_id = session_id.to_string();
        self.context_menu_run = None;
        self.persist_geometry();
    }

    /// A run link restores the editor unless a global view covers it.
    pub(crate) fn show_run(&mut self, session_id: &str) {
        self.switch_session(session_id);
        if self
            .active_session()
            .and_then(|s| s.active_tab())
            .is_none_or(|tab| {
                matches!(
                    tab.kind,
                    TabKind::FactoryView { .. } | TabKind::Workflow { .. }
                )
            })
        {
            if let Some(id) = self.active_run().map(|r| r.id.clone()) {
                let target = self
                    .open_decisions
                    .get(&id)
                    .and_then(|list| list.iter().find(|d| d.open))
                    .map(|d| crate::inbox::InboxTarget::Decision(id.clone(), d.id.clone()))
                    .unwrap_or(crate::inbox::InboxTarget::Run(id));
                self.open_case(&target);
            }
        }
    }

    /// Closes a top-level session tab without deleting the run on the daemon.
    pub fn close_session_tab(&mut self, session_id: &str) {
        if let Some(pos) = self.session_tabs.iter().position(|s| s == session_id) {
            self.session_tabs.remove(pos);
            if self.active_session_id == session_id {
                self.active_session_id = self
                    .session_tabs
                    .get(pos.min(self.session_tabs.len().saturating_sub(1)))
                    .cloned()
                    .unwrap_or_else(|| OVERVIEW_SESSION_ID.to_string());
            }
            self.persist_geometry();
        }
    }

    /// Resolves the canonical local worktree directory for `session_id` (shared across
    /// `open_file_tab`, `file_content_for_session`, diff fallbacks, and palette previews).
    #[must_use]
    pub fn worktree_for_session(&self, session_id: &str) -> Option<PathBuf> {
        if self.active_daemon.is_remote {
            return None;
        }
        if let Some(run) = self.runs.iter().find(|r| r.id.as_str() == session_id) {
            return self.local_worktree_for_run(&run.id);
        }
        if let Some(sess) = self.sessions.get(session_id) {
            if let Some(ref p) = sess.worktree_path {
                if p.is_dir() {
                    return Some(p.clone());
                }
            }
        }
        if let Some(project) = self.projects.first() {
            let p = PathBuf::from(&project.path);
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    /// Builds a worktree-scoped cache key for `cached_file_contents` so repositories sharing
    /// identical relative paths (such as `src/lib.rs`) never collide across sessions.
    #[must_use]
    pub fn scoped_file_cache_key(worktree: Option<&Path>, rel_path: &str) -> String {
        match worktree {
            Some(wt) => format!("{}\0{rel_path}", wt.display()),
            None => rel_path.to_string(),
        }
    }

    /// Looks up cached file preview text scoped to `session_id`'s resolved worktree, falling
    /// back to unscoped preview fixtures only when no local worktree is bound or in preview mode.
    #[must_use]
    pub fn file_content_for_session(&self, session_id: &str, rel_path: &str) -> Option<&str> {
        let worktree = self.worktree_for_session(session_id);
        if let Some(ref wt) = worktree {
            let scoped = Self::scoped_file_cache_key(Some(wt.as_path()), rel_path);
            if let Some(content) = self.cached_file_contents.get(&scoped) {
                return Some(content.as_str());
            }
        }
        if worktree.is_none() || self.active_daemon.is_preview {
            return self.cached_file_contents.get(rel_path).map(String::as_str);
        }
        None
    }

    /// Opens a file tab inside the active session and records it in continuity state.
    pub fn open_file_tab(&mut self, path: String, line: Option<u32>) {
        let worktree = self.worktree_for_session(&self.active_session_id);
        let cache_key = Self::scoped_file_cache_key(worktree.as_deref(), &path);
        if let std::collections::btree_map::Entry::Vacant(entry) =
            self.cached_file_contents.entry(cache_key)
        {
            if let Some(content) = read_worktree_file_preview(worktree.as_deref(), &path) {
                entry.insert(content);
            }
        }
        let session = self.active_session_mut();
        session.open_or_focus_tab(EditorTab::file(path, line));
    }

    /// Opens a Plan Review tab for `(run_id, decision_id)`, switching to that run's session.
    pub fn open_decision_tab(&mut self, run_id: &RunId, decision_id: &DecisionId) {
        let run_key = run_id.as_str().to_string();
        self.switch_session(&run_key);
        let label = self
            .loaded_decisions
            .get(decision_id)
            .map(|d| format!("Review · {}", d.node))
            .unwrap_or_else(|| format!("Review · {}", short_decision_id(decision_id)));
        let tab = EditorTab::plan_review(run_id.clone(), decision_id.clone(), label);
        let session = self.active_session_mut();
        session.open_or_focus_tab(tab);
    }

    pub(crate) fn can_create_workflow(&self) -> bool {
        !self.is_read_only()
            && self.maintenance_reason.is_none()
            && self
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::WorkflowSave))
            && (self.workspace_picker.access_checks_enabled != Some(true)
                || (self.is_admin() && self.workspace_picker.can_manage)
                || self
                    .workspace_picker
                    .items
                    .iter()
                    .flat_map(|w| {
                        w.projects.iter().filter(|p| {
                            effective_project_access(w, p).is_some_and(|grant| grant >= Access::Run)
                        })
                    })
                    .collect::<BTreeSet<_>>()
                    .len()
                    == 1)
    }

    pub(crate) fn workflow_name_error(&self, name: &str) -> Option<&'static str> {
        if !name.starts_with(|c: char| c.is_ascii_lowercase())
            || name.len() > 48
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            Some("Use up to 48 lowercase letters, digits or hyphens. Start with a letter.")
        } else if self.workflows.iter().any(|wf| wf.name == name)
            || self.workflow_editors.contains_key(name)
        {
            Some("This name is already in the catalog or open in Studio.")
        } else {
            None
        }
    }

    /// Only Save publishes the draft. An absent revision makes a concurrent creation a conflict.
    pub(crate) fn create_workflow_draft(&mut self, name: &str) -> bool {
        if !self.can_create_workflow() || self.workflow_name_error(name).is_some() {
            return false;
        }
        let source = yunta_domain::workflow::workflow_skeleton(name, "one-node");
        self.workflow_editors.insert(
            name.to_owned(),
            WorkflowEditorState::open(name.to_owned(), WorkflowPlace::Project, source, None),
        );
        self.open_workflow_tab(name.to_owned());
        true
    }

    /// Include unsaved editors for navigation only. A draft cannot be launched.
    pub(crate) fn workflow_catalog(&self) -> Vec<WorkflowSummaryView> {
        let mut items = self.workflows.clone();
        for (name, ed) in &self.workflow_editors {
            if !ed.saved_source.is_empty() || self.workflows.iter().any(|wf| &wf.name == name) {
                continue;
            }
            let parsed = yunta_domain::workflow::parse_workflow(&ed.draft_source).ok();
            items.push(WorkflowSummaryView {
                has_agents: true,
                inputs: Vec::new(),
                name: name.clone(),
                place: ed.place.clone(),
                description: "Unsaved draft in Studio".into(),
                node_count: parsed.map_or(0, |wf| wf.nodes.len()),
            });
        }
        items.sort_by_key(|item| {
            self.recent_workflows
                .iter()
                .position(|name| name == &item.name)
                .unwrap_or(usize::MAX)
        });
        items
    }

    /// Opens a workflow YAML + GPU DAG canvas tab inside the active session.
    pub fn open_workflow_tab(&mut self, name: String) {
        self.recent_workflows.retain(|n| n != &name);
        self.recent_workflows.insert(0, name.clone());
        self.recent_workflows.truncate(8);
        let session = self.active_session_mut();
        session.open_or_focus_tab(EditorTab::workflow(name));
    }

    /// Opens a control-plane tab inside the active session.
    pub fn open_factory_tab(&mut self, section: FactorySection) {
        if section == FactorySection::Inbox {
            self.open_inbox();
            return;
        }
        let session = self.active_session_mut();
        session.open_or_focus_tab(EditorTab::factory_view(section));
    }

    /// Returns the scoped answer stored for `(decision_id, question_id)`.
    #[must_use]
    pub fn question_answer(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
        question_id: &str,
    ) -> Option<&str> {
        let map = &self.sessions.get(run_id.as_str())?.question_answers;
        let scoped = scoped_question_key(decision_id, question_id);
        map.get(&scoped)
            .or_else(|| map.get(question_id))
            .map(String::as_str)
    }

    /// Returns only the answers belonging to `decision_id`'s declared questions so stale
    /// answers from previous decisions in the same run never leak into `decision.resolve`.
    #[must_use]
    pub fn answers_for_decision(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
    ) -> BTreeMap<String, serde_json::Value> {
        let Some(dec) = self.loaded_decisions.get(decision_id) else {
            return BTreeMap::new();
        };
        let Some(ref qdoc) = dec.questions else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for q in &qdoc.questions {
            let qid = q.id.as_str();
            if let Some(val) = self.question_answer(run_id, decision_id, qid) {
                if !val.trim().is_empty() {
                    out.insert(qid.to_string(), serde_json::Value::String(val.to_string()));
                }
            }
        }
        out
    }

    /// Returns any required question IDs on `decision_id` that have neither an explicit
    /// operator answer nor an `assumes` default.
    #[must_use]
    pub fn unanswered_required_questions(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
    ) -> Vec<String> {
        let Some(dec) = self.loaded_decisions.get(decision_id) else {
            return Vec::new();
        };
        let Some(ref qdoc) = dec.questions else {
            return Vec::new();
        };
        qdoc.questions
            .iter()
            .filter(|q| {
                if !q.required || q.assumes.is_some() {
                    return false;
                }
                let qid = q.id.as_str();
                self.question_answer(run_id, decision_id, qid)
                    .is_none_or(|val| val.trim().is_empty())
            })
            .map(|q| q.id.to_string())
            .collect()
    }

    /// Picks the canonical offered option from `decision_id`'s menu for keyboard shortcuts
    /// (`want_adjust = false` selects the primary forward/answer option; `want_adjust = true`
    /// selects the primary adjustment/loopback option).
    #[must_use]
    pub fn preferred_arm_option(
        &self,
        decision_id: &DecisionId,
        want_adjust: bool,
    ) -> Option<OptionId> {
        let dec = self.loaded_decisions.get(decision_id)?;
        if !dec.open {
            return None;
        }
        if want_adjust {
            dec.menu
                .iter()
                .find(|m| m.offered && (m.option.as_str() == "adjust" || m.next_round.is_some()))
                .or_else(|| {
                    dec.menu
                        .iter()
                        .find(|m| m.offered && m.option.as_str().contains("revise"))
                })
                .map(|m| m.option.clone())
        } else {
            dec.menu
                .iter()
                .find(|m| m.offered && m.recommended)
                .or_else(|| {
                    dec.menu.iter().find(|m| {
                        m.offered
                            && matches!(
                                m.option.as_str(),
                                "answer" | "approve" | "ship" | "proceed"
                            )
                    })
                })
                .or_else(|| {
                    dec.menu
                        .iter()
                        .find(|m| m.offered && m.next_round.is_none())
                })
                .or_else(|| dec.menu.iter().find(|m| m.offered))
                .map(|m| m.option.clone())
        }
    }

    /// Validates whether `(run_id, decision_id, option)` may be armed for Layer 2 confirmation.
    pub fn can_arm_confirmation(
        &self,
        decision_id: &DecisionId,
        option: &OptionId,
    ) -> Result<(), String> {
        if !self.online() {
            return Err("Reconnect and review the current decision before confirming.".to_string());
        }
        if !self.can_answer_decision(decision_id) {
            return Err(
                "Your role can inspect this decision. An approver can answer it.".to_string(),
            );
        }
        if self.stale_decisions.contains(decision_id) {
            return Err(
                "Decision is refreshing; wait for latest state before signing.".to_string(),
            );
        }
        if let Some(dec) = self.loaded_decisions.get(decision_id) {
            if !dec.open {
                return Err("Decision is already resolved.".to_string());
            }
            if !dec.menu.is_empty() {
                match dec.menu.iter().find(|m| &m.option == option) {
                    Some(entry) if entry.offered => {}
                    Some(entry) => {
                        return Err(entry.not_offered_reason.clone().unwrap_or_else(|| {
                            format!("Option `{}` is not currently offered.", option_label(entry))
                        }));
                    }
                    None => {
                        return Err(format!("Option `{option}` is not on this decision menu."));
                    }
                }
            }
        }
        Ok(())
    }

    /// Toggles splitting the active tab into the right-hand split pane (`Cmd+\`).
    pub fn toggle_split_right(&mut self) {
        let session = self.active_session_mut();
        if session.split_right_tab.is_some() {
            session.split_right_tab = None;
        } else if let Some(tab) = session.active_tab().cloned() {
            session.split_right_tab = Some(tab);
        }
    }

    /// Marks `place` as opened/viewed for a specific `(run_id, decision_id)`.
    ///
    /// Returns `true` when `place` was newly recorded so callers can emit
    /// `Method::DecisionMarkOpened` once per `(decision_id, place)`.
    pub fn mark_place_opened_for_decision(
        &mut self,
        run_id: &RunId,
        decision_id: &DecisionId,
        place: impl Into<String>,
    ) -> bool {
        let key = run_id.as_str().to_string();
        let sess = self
            .sessions
            .entry(key.clone())
            .or_insert_with(|| SessionContinuity::new(key));
        sess.opened_places
            .entry(decision_id.clone())
            .or_default()
            .insert(place.into())
    }

    /// Returns the set of opened places recorded specifically for `(run_id, decision_id)`.
    #[must_use]
    pub fn opened_places_for_decision(
        &self,
        run_id: &RunId,
        decision_id: &DecisionId,
    ) -> BTreeSet<String> {
        self.sessions
            .get(run_id.as_str())
            .and_then(|s| s.opened_places.get(decision_id))
            .cloned()
            .unwrap_or_default()
    }

    /// Updates a passage-keyed note draft for `run_id` explicitly (safe in tear-off windows)
    /// and invalidates any armed confirmation.
    pub fn set_note_draft_for_run(&mut self, run_id: &RunId, passage_key: String, text: String) {
        let key = run_id.as_str().to_string();
        self.sessions
            .entry(key.clone())
            .or_insert_with(|| SessionContinuity::new(key))
            .note_drafts
            .insert(passage_key, text);
        self.invalidate_review_arm();
    }

    /// Removes a passage-keyed note draft for `run_id` after `decision.note` succeeds.
    pub fn remove_note_draft_for_run(&mut self, run_id: &RunId, passage_key: &str) {
        if let Some(sess) = self.sessions.get_mut(run_id.as_str()) {
            sess.note_drafts.remove(passage_key);
        }
    }

    /// Updates a passage-keyed note draft on the active session and invalidates any armed confirmation.
    pub fn set_note_draft(&mut self, passage_key: String, text: String) {
        self.active_session_mut()
            .note_drafts
            .insert(passage_key, text);
        self.invalidate_review_arm();
    }

    /// Updates a structured question answer scoped to `(run_id, decision_id)` explicitly
    /// (safe in multi-window tear-offs) and invalidates any armed confirmation.
    pub fn set_question_answer_for_run_decision(
        &mut self,
        run_id: &RunId,
        decision_id: &DecisionId,
        question_id: &str,
        answer: String,
    ) {
        let run_key = run_id.as_str().to_string();
        let key = scoped_question_key(decision_id, question_id);
        self.sessions
            .entry(run_key.clone())
            .or_insert_with(|| SessionContinuity::new(run_key))
            .question_answers
            .insert(key, answer);
        self.invalidate_review_arm();
    }

    /// An old draft stays bound to its visit even if a replacement agent starts.
    #[must_use]
    pub fn live_agent<'a>(
        &self,
        run: &'a RunView,
    ) -> Option<&'a yunta_protocol::views::SessionView> {
        let mut live = run
            .sessions
            .iter()
            .filter(|a| a.active && !a.parked && run.status == RunStatus::Running);
        let state = self.sessions.get(run.id.as_str());
        if let Some((id, visit)) = state.and_then(|s| s.live_target.as_ref()) {
            return live.find(|a| &a.id == id && a.visit == *visit);
        }
        let first = live.next()?;
        live.next().is_none().then_some(first)
    }

    /// Selecting a different visit never transfers a draft to another agent.
    pub fn select_agent(&mut self, id: &RunId, target: (yunta_domain::id::SessionId, u32)) {
        let Some(state) = self.sessions.get_mut(id.as_str()) else {
            return;
        };
        if !state.steer_draft.is_empty() && state.live_target.as_ref() != Some(&target) {
            self.status_notice = Some(StatusNotice {
                message: "Copy or clear your draft before changing agents.".into(),
                is_error: true,
            });
            return;
        }
        state.live_target = Some(target);
        self.right_dock_open = true;
        self.focused_pane = FocusedPane::Agent;
    }

    /// Updates the unsent steer composer draft for a specific `run_id`.
    pub fn set_steer_draft_for_run(&mut self, run_id: &RunId, text: String) {
        let run_key = run_id.as_str().to_string();
        self.sessions
            .entry(run_key.clone())
            .or_insert_with(|| SessionContinuity::new(run_key))
            .steer_draft = text;
    }

    /// Updates the unsent steer composer draft for the active session.
    pub fn set_steer_draft(&mut self, text: String) {
        let target = self
            .active_run()
            .and_then(|run| self.live_agent(run))
            .map(|a| (a.id.clone(), a.visit));
        let state = self.active_session_mut();
        if state.steer_draft.is_empty() && !text.is_empty() && target.is_some() {
            state.live_target = target;
        }
        state.steer_draft = text;
    }

    /// Returns a rejected message to its own empty composer. When the operator has
    /// moved on, the original turn remains readable without changing the new draft.
    pub fn rollback_optimistic_steer(
        &mut self,
        run_id: &RunId,
        target: &(yunta_domain::id::SessionId, u32),
        seq: u64,
        message: &str,
    ) {
        if !self.runs.iter().any(|r| r.id == *run_id) {
            return;
        }
        let restore = self
            .sessions
            .get_mut(run_id.as_str())
            .is_some_and(|session| {
                if session.live_target.as_ref() != Some(target) || !session.steer_draft.is_empty() {
                    return false;
                }
                session.steer_draft = message.to_string();
                true
            });
        let Some(stream) = self.voice_streams.get_mut(run_id) else {
            return;
        };
        let Some(pos) = stream.iter().rposition(|entry| {
            entry.seq == seq
                && entry.source.as_ref() == Some(&target.0)
                && matches!(entry.kind, VoiceEntryKind::OperatorSteer)
                && entry.text == message
        }) else {
            return;
        };
        if restore {
            stream.remove(pos);
        } else if let Some(entry) = stream.get_mut(pos) {
            entry.kind = VoiceEntryKind::SystemNotice;
            entry.text = format!("Send failed · {} · visit {}\n{message}", target.0, target.1);
        }
    }

    /// Updates scroll and cursor position for a specific `session_id` explicitly (safe in split
    /// panes and tear-off windows).
    pub fn set_scroll_and_cursor_for_session(
        &mut self,
        session_id: &str,
        open_file: Option<String>,
        scroll_offset: usize,
        line: usize,
        col: usize,
    ) {
        let key = session_id.to_string();
        let session = self
            .sessions
            .entry(key.clone())
            .or_insert_with(|| SessionContinuity::new(key));
        if let Some(path) = open_file {
            session.open_file = Some(path);
        }
        session.scroll_offset = scroll_offset;
        session.cursor_line = line.max(1);
        session.cursor_col = col.max(1);
    }

    /// Updates scroll and cursor position for the active session.
    pub fn set_scroll_and_cursor(&mut self, scroll_offset: usize, line: usize, col: usize) {
        let session = self.active_session_mut();
        session.scroll_offset = scroll_offset;
        session.cursor_line = line.max(1);
        session.cursor_col = col.max(1);
    }

    /// Returns the monotonic invalidation sequence for `decision_id` so an in-flight
    /// `decision.get` that raced with a newer run summary cannot overwrite fresher state.
    #[must_use]
    pub fn decision_invalidation_seq(&self, decision_id: &DecisionId) -> u64 {
        self.decision_invalidation_seq
            .get(decision_id)
            .copied()
            .unwrap_or(0)
    }

    /// Records that `decision_id` was asked for while its read is in flight: the read that lands
    /// sees a newer sequence than it started with and reads once more, because what it carries
    /// may predate the ask. Not a stale mark: the view on display is not known to be old, so
    /// nothing disarms.
    pub fn owe_decision_read(&mut self, decision_id: &DecisionId) {
        let seq = self
            .decision_invalidation_seq
            .entry(decision_id.clone())
            .or_insert(0);
        *seq = seq.saturating_add(1);
    }

    pub(crate) fn mark_decision_stale(&mut self, decision_id: DecisionId) {
        self.owe_decision_read(&decision_id);
        if self.stale_decisions.insert(decision_id.clone()) {
            for session in self.sessions.values_mut() {
                session.opened_places.remove(&decision_id);
            }
        }
    }

    /// Applies a full `run.list` snapshot while preserving surviving sessions' continuity state,
    /// reconciling departed runs (cleaning sessions, voice streams, decisions, and torn-off
    /// windows), and marking changed reviews stale.
    pub fn apply_runs_snapshot(&mut self, runs: Vec<RunView>) -> Vec<AnyWindowHandle> {
        self.apply_runs_snapshot_reconciling(runs, true)
    }

    /// Applies a `run.list` snapshot. When `exhaustive` is `true` (all pages collected), runs
    /// absent from the snapshot are reconciled as deleted; when `false` (truncated pagination),
    /// existing continuity for runs on unfetched pages is preserved.
    pub fn apply_runs_snapshot_reconciling(
        &mut self,
        runs: Vec<RunView>,
        exhaustive: bool,
    ) -> Vec<AnyWindowHandle> {
        let base_seq = self.run_mutation_seq;
        self.apply_runs_snapshot_from(runs, exhaustive, base_seq)
    }

    /// Applies a `run.list` snapshot started at `base_mutation_seq`, fencing against intervening
    /// `RunDeleted` / `RunChanged` pushes so a slower full refresh can never resurrect a deleted
    /// run, delete a newly pushed run, or regress a newer revision.
    pub fn apply_runs_snapshot_from(
        &mut self,
        runs: Vec<RunView>,
        exhaustive: bool,
        base_mutation_seq: u64,
    ) -> Vec<AnyWindowHandle> {
        let existing_by_id: BTreeMap<RunId, RunView> = self
            .runs
            .iter()
            .map(|r| (r.id.clone(), r.clone()))
            .collect();

        // Filter out runs deleted after this refresh began and keep newer local revisions.
        let mut normalized_runs: Vec<RunView> = Vec::with_capacity(runs.len());
        let mut seen_incoming: BTreeSet<RunId> = BTreeSet::new();
        for incoming in runs {
            if self
                .deleted_run_seqs
                .get(&incoming.id)
                .is_some_and(|&del_seq| del_seq > base_mutation_seq)
            {
                continue;
            }
            if !seen_incoming.insert(incoming.id.clone()) {
                continue;
            }
            if let Some(prev) = existing_by_id.get(&incoming.id) {
                if prev.revision > incoming.revision {
                    normalized_runs.push(prev.clone());
                    continue;
                }
            }
            normalized_runs.push(incoming);
        }

        // Preserve runs created by live push after this refresh began (even when exhaustive),
        // and preserve runs on unfetched pages when pagination was non-exhaustive.
        for prev in &self.runs {
            if seen_incoming.contains(&prev.id) {
                continue;
            }
            let created_after_base = self
                .created_run_seqs
                .get(&prev.id)
                .is_some_and(|&seq| seq > base_mutation_seq);
            if !exhaustive || created_after_base {
                normalized_runs.push(prev.clone());
            }
        }

        let merged_run_ids: BTreeSet<RunId> =
            normalized_runs.iter().map(|r| r.id.clone()).collect();
        let merged_ids: BTreeSet<String> = normalized_runs
            .iter()
            .map(|r| r.id.as_str().to_string())
            .collect();

        let mut closed_handles: Vec<AnyWindowHandle> = Vec::new();
        if exhaustive {
            // Collect departed runs so a full resync cleans up missed `RunDeleted` pushes.
            let mut departed: BTreeSet<RunId> = self
                .runs
                .iter()
                .filter(|r| !merged_run_ids.contains(&r.id))
                .map(|r| r.id.clone())
                .collect();
            for rid in self.voice_streams.keys() {
                if !merged_run_ids.contains(rid) {
                    departed.insert(rid.clone());
                }
            }
            for dec in self.loaded_decisions.values() {
                if !merged_run_ids.contains(&dec.run) {
                    departed.insert(dec.run.clone());
                }
            }
            for rid in departed {
                closed_handles.extend(self.apply_run_deleted(&rid));
            }

            // Sweep persisted orphan sessions that never appeared in the authoritative snapshot.
            let orphan_sessions: Vec<String> = self
                .sessions
                .keys()
                .filter(|id| id.as_str() != OVERVIEW_SESSION_ID && !merged_ids.contains(*id))
                .cloned()
                .collect();
            for sid in orphan_sessions {
                self.sessions.remove(&sid);
                self.file_trees.remove(&sid);
            }

            // Close any orphaned tear-off whose session_id is no longer present in `runs`,
            // cleaning up window-scoped confirmations and palette state identically to close.
            let orphan_tear_ids: Vec<u64> = self
                .torn_off_tabs
                .iter()
                .filter(|(_, t)| {
                    t.session_id != OVERVIEW_SESSION_ID && !merged_ids.contains(&t.session_id)
                })
                .map(|(id, _)| *id)
                .collect();
            for tid in orphan_tear_ids {
                if let Some(torn) = self.torn_off_tabs.remove(&tid) {
                    if let Some(handle) = torn.window_handle {
                        closed_handles.push(handle);
                    }
                }
                let origin = WindowOrigin::TearOff(tid);
                if self
                    .armed_confirmation
                    .as_ref()
                    .is_some_and(|a| a.source_window == origin)
                {
                    self.invalidate_review_arm();
                }
                if self
                    .armed_migration_confirmation
                    .as_ref()
                    .is_some_and(|a| a.source_window == origin)
                {
                    self.armed_migration_confirmation = None;
                }
                if self.palette_window == Some(origin) {
                    self.close_palette();
                }
            }
        }

        let prev_open_map = if exhaustive {
            std::mem::take(&mut self.open_decisions)
        } else {
            self.open_decisions.clone()
        };
        self.runs = normalized_runs;
        let mut invalidate_arm = false;
        let mut stale_ids: Vec<DecisionId> = Vec::new();
        for run in &self.runs {
            let open: Vec<DecisionSummaryView> =
                run.decisions.iter().filter(|d| d.open).cloned().collect();
            let prev_open = prev_open_map.get(&run.id).cloned().unwrap_or_default();
            let decisions_changed = prev_open != open;
            if open.is_empty() {
                self.open_decisions.remove(&run.id);
            } else {
                self.open_decisions.insert(run.id.clone(), open);
            }
            for summary in &run.decisions {
                let loaded_mismatch =
                    self.loaded_decisions
                        .get(&summary.id)
                        .is_some_and(|loaded| {
                            loaded.open != summary.open
                                || loaded.notes.len() != summary.note_count
                                || loaded.resolved_option != summary.resolved_option
                        });
                let prev_summary_changed = prev_open
                    .iter()
                    .find(|d| d.id == summary.id)
                    .is_some_and(|p| p != summary);
                if loaded_mismatch || prev_summary_changed {
                    stale_ids.push(summary.id.clone());
                }
            }
            let armed_stale = self.armed_confirmation.as_ref().is_some_and(|arm| {
                arm.run_id == run.id
                    && (decisions_changed
                        || arm
                            .expected_run_revision
                            .is_some_and(|rev| rev != run.revision))
            });
            if armed_stale {
                invalidate_arm = true;
            }

            let key = run.id.as_str().to_string();
            let entry = self
                .sessions
                .entry(key.clone())
                .or_insert_with(|| SessionContinuity::new(key.clone()));
            if let Some(tree) = run.trees.first() {
                entry.worktree_path = Some(PathBuf::from(&tree.path));
            }
            if entry.open_tabs.is_empty() {
                populate_default_session_tabs(entry, run);
            }
            if !self.session_tabs.iter().any(|s| s == &key) {
                self.session_tabs.push(key);
            }
        }
        for id in stale_ids {
            self.mark_decision_stale(id);
        }
        if invalidate_arm {
            self.invalidate_review_arm();
        }

        if exhaustive {
            self.session_tabs.retain(|id| merged_ids.contains(id));
        }

        let overview_has_active_tab = self.active_session_id == OVERVIEW_SESSION_ID
            && self
                .sessions
                .get(OVERVIEW_SESSION_ID)
                .is_some_and(|sess| !sess.open_tabs.is_empty());

        if !overview_has_active_tab
            && (self.active_session_id == OVERVIEW_SESSION_ID
                || !merged_ids.contains(&self.active_session_id))
        {
            let preserved_factory_tab = self
                .sessions
                .get(&self.active_session_id)
                .and_then(|sess| sess.active_tab())
                .filter(|tab| matches!(tab.kind, TabKind::FactoryView { .. }))
                .cloned();
            if let Some(factory_tab) = preserved_factory_tab {
                let overview = self
                    .sessions
                    .entry(OVERVIEW_SESSION_ID.to_string())
                    .or_insert_with(|| SessionContinuity::new(OVERVIEW_SESSION_ID));
                overview.open_or_focus_tab(factory_tab);
                self.active_session_id = OVERVIEW_SESSION_ID.to_string();
            } else if let Some(first_waiting) = self
                .runs
                .iter()
                .find(|r| r.status == RunStatus::Waiting)
                .or_else(|| self.runs.first())
            {
                self.active_session_id = first_waiting.id.as_str().to_string();
            } else {
                self.active_session_id = OVERVIEW_SESSION_ID.to_string();
            }
        }

        if let Some(msg) = self.connected_role.and_then(read_only_role_notice) {
            self.operational_state = OperationalState::ReadOnly(msg);
        } else if self.runs.is_empty() && !self.active_daemon.is_preview {
            if !self.is_read_only() {
                self.operational_state = OperationalState::Empty;
            }
        } else if matches!(
            self.operational_state,
            OperationalState::Loading | OperationalState::Empty | OperationalState::Error(_)
        ) {
            self.operational_state = OperationalState::Normal;
        }
        closed_handles
    }

    /// Applies a single live `RunView` update without clobbering any local editor/draft continuity,
    /// inserting the run if it is newly created (such as `run.start` or live subscription pushes).
    pub fn apply_run_update(&mut self, run: RunView) {
        self.apply_run_update_inner(run, true);
    }

    /// Applies an update strictly to an already-tracked run (used by late lifecycle and resolve
    /// RPC responses so a response racing with `RunDeleted` can never resurrect a deleted run).
    pub fn apply_existing_run_update(&mut self, run: RunView) {
        self.apply_run_update_inner(run, false);
    }

    fn apply_run_update_inner(&mut self, run: RunView, allow_insert: bool) {
        if let Some(existing) = self.runs.iter().find(|r| r.id == run.id) {
            // Reject stale out-of-order updates before mutating any derived state.
            if run.revision < existing.revision {
                return;
            }
        } else if !allow_insert {
            return;
        }

        let prev_open = self
            .open_decisions
            .get(&run.id)
            .cloned()
            .unwrap_or_default();
        let open: Vec<DecisionSummaryView> =
            run.decisions.iter().filter(|d| d.open).cloned().collect();
        let decisions_changed = prev_open != open;
        if open.is_empty() {
            self.open_decisions.remove(&run.id);
        } else {
            self.open_decisions.insert(run.id.clone(), open);
        }
        let mut stale_ids: Vec<DecisionId> = Vec::new();
        for summary in &run.decisions {
            let loaded_mismatch = self
                .loaded_decisions
                .get(&summary.id)
                .is_some_and(|loaded| {
                    loaded.open != summary.open
                        || loaded.notes.len() != summary.note_count
                        || loaded.resolved_option != summary.resolved_option
                });
            let prev_summary_changed = prev_open
                .iter()
                .find(|d| d.id == summary.id)
                .is_some_and(|p| p != summary);
            if loaded_mismatch || prev_summary_changed {
                stale_ids.push(summary.id.clone());
            }
        }
        for id in stale_ids {
            self.mark_decision_stale(id);
        }
        if self.armed_confirmation.as_ref().is_some_and(|arm| {
            arm.run_id == run.id
                && (decisions_changed
                    || arm
                        .expected_run_revision
                        .is_some_and(|rev| rev != run.revision))
        }) {
            self.invalidate_review_arm();
        }

        let key = run.id.as_str().to_string();
        if let Some(existing) = self.runs.iter_mut().find(|r| r.id == run.id) {
            *existing = run.clone();
        } else {
            self.run_mutation_seq = self.run_mutation_seq.saturating_add(1);
            self.deleted_run_seqs.remove(&run.id);
            self.created_run_seqs
                .insert(run.id.clone(), self.run_mutation_seq);
            self.runs.insert(0, run.clone());
        }

        let session = self
            .sessions
            .entry(key.clone())
            .or_insert_with(|| SessionContinuity::new(key.clone()));
        if let Some(tree) = run.trees.first() {
            session.worktree_path = Some(PathBuf::from(&tree.path));
        }
        if session.open_tabs.is_empty() {
            populate_default_session_tabs(session, &run);
        }
        if !self.session_tabs.iter().any(|s| s == &key) {
            self.session_tabs.push(key);
        }
        let overview_has_active_tab = self.active_session_id == OVERVIEW_SESSION_ID
            && self
                .sessions
                .get(OVERVIEW_SESSION_ID)
                .is_some_and(|sess| !sess.open_tabs.is_empty());
        if self.active_session_id == OVERVIEW_SESSION_ID && !overview_has_active_tab {
            self.active_session_id = run.id.as_str().to_string();
        }
        if matches!(
            self.operational_state,
            OperationalState::Loading | OperationalState::Empty
        ) {
            self.operational_state = OperationalState::Normal;
        }
    }

    /// Applies a loaded full [`DecisionView`]. A view that changed closes the armed
    /// confirmation, and the engine's words that refused it outlive it on the decision's place.
    /// An option the person pressed while the decision withheld it opens its confirmation when
    /// this view offers it and no other confirmation was open, and says again why when it still
    /// withholds it.
    pub fn apply_decision_loaded(&mut self, decision: DecisionView) {
        let asked = self
            .asked_withheld
            .take_if(|asked| asked.decision_id == decision.id);
        let armed_before = self.armed_confirmation.is_some();
        self.stale_decisions.remove(&decision.id);
        if let Some(prev) = self.loaded_decisions.get(&decision.id) {
            if prev != &decision {
                let refusal = self
                    .armed_confirmation
                    .as_ref()
                    .filter(|arm| arm.decision_id == decision.id)
                    .and_then(|arm| arm.refusal.clone());
                self.invalidate_review_arm();
                if let Some(words) = refusal {
                    self.say_about_decision(decision.id.clone(), DecisionWords::Refused(words));
                }
            }
        }
        let is_round_3 = decision.open
            && decision
                .menu
                .iter()
                .any(|m| m.next_round.is_some_and(|r| r >= 3));
        if is_round_3 && matches!(self.operational_state, OperationalState::Normal) {
            self.operational_state = OperationalState::Round3(
                "Final adjustment round available: review changes carefully before signing."
                    .to_string(),
            );
        } else if !decision.open && matches!(self.operational_state, OperationalState::Round3(_)) {
            self.operational_state = OperationalState::Normal;
        }
        self.loaded_decisions.insert(decision.id.clone(), decision);
        if let Some(asked) = asked.filter(|_| !armed_before) {
            self.arm_confirmation(
                asked.run_id,
                asked.decision_id,
                asked.option,
                asked.source_window,
                Instant::now(),
            );
        }
    }

    /// Removes a permanently deleted run from all local caches, session tabs, and tear-offs,
    /// returning any GPUI tear-off window handles that belonged to the deleted run so the caller
    /// can close those native windows cleanly.
    pub fn apply_run_deleted(&mut self, run_id: &RunId) -> Vec<AnyWindowHandle> {
        let id_str = run_id.as_str().to_string();
        self.inbox.forget_run(run_id);
        self.run_mutation_seq = self.run_mutation_seq.saturating_add(1);
        self.created_run_seqs.remove(run_id);
        self.deleted_run_seqs
            .insert(run_id.clone(), self.run_mutation_seq);
        self.runs.retain(|r| &r.id != run_id);
        self.open_decisions.remove(run_id);
        let removed_decs: Vec<DecisionId> = self
            .loaded_decisions
            .iter()
            .filter_map(|(did, dec)| (&dec.run == run_id).then_some(did.clone()))
            .collect();
        for did in removed_decs {
            self.loaded_decisions.remove(&did);
            self.stale_decisions.remove(&did);
        }
        self.voice_streams.remove(run_id);
        self.file_trees.remove(&id_str);
        self.sessions.remove(&id_str);
        self.session_tabs.retain(|sid| sid != &id_str);

        let torn_ids: Vec<u64> = self
            .torn_off_tabs
            .iter()
            .filter_map(|(&tid, entry)| {
                let matches_run = entry.session_id == id_str
                    || matches!(
                        entry.tab.kind,
                        TabKind::Session { run_id: ref r }
                            | TabKind::PlanReview { run_id: ref r, .. }
                            if r == run_id
                    );
                matches_run.then_some(tid)
            })
            .collect();
        let mut closed_handles = Vec::new();
        for tid in torn_ids {
            if let Some(removed) = self.torn_off_tabs.remove(&tid) {
                let origin = WindowOrigin::TearOff(tid);
                if self
                    .armed_confirmation
                    .as_ref()
                    .is_some_and(|arm| arm.source_window == origin)
                {
                    self.armed_confirmation = None;
                }
                if self
                    .armed_migration_confirmation
                    .as_ref()
                    .is_some_and(|arm| arm.source_window == origin)
                {
                    self.armed_migration_confirmation = None;
                }
                if self.palette_window == Some(origin) {
                    self.close_palette();
                }
                if let Some(h) = removed.window_handle {
                    closed_handles.push(h);
                }
            }
        }

        if self.active_session_id == id_str {
            self.active_session_id = self
                .session_tabs
                .first()
                .cloned()
                .or_else(|| self.runs.first().map(|r| r.id.as_str().to_string()))
                .unwrap_or_else(|| OVERVIEW_SESSION_ID.to_string());
        }
        if self.context_menu_run.as_ref() == Some(run_id) {
            self.context_menu_run = None;
        }
        if self
            .armed_confirmation
            .as_ref()
            .is_some_and(|arm| &arm.run_id == run_id)
        {
            self.invalidate_review_arm();
        }
        if self.runs.is_empty() && !self.active_daemon.is_preview && !self.is_read_only() {
            self.operational_state = OperationalState::Empty;
        }
        self.persist_geometry();
        closed_handles
    }

    fn retain_decision_access(&self, run: &RunId, summaries: &mut [DecisionSummaryView]) {
        let Some(previous) = self.open_decisions.get(run) else {
            return;
        };
        for current in summaries
            .iter_mut()
            .filter(|d| d.open && d.can_resolve.is_none())
        {
            current.can_resolve = previous
                .iter()
                .find(|d| d.id == current.id)
                .and_then(|known| known.can_resolve);
        }
    }

    /// Applies one decoded server-pushed [`SubscriptionEvent`].
    pub fn apply_subscription_event(&mut self, event: SubscriptionEvent) {
        match event {
            SubscriptionEvent::RunChanged { mut change, .. } => {
                self.retain_decision_access(&change.run_id, &mut change.snapshot.decisions);
                self.apply_run_update(change.snapshot);
            }
            SubscriptionEvent::RunVoice {
                run_id, message, ..
            } => {
                self.append_voice_entry(run_id, VoiceEntry::from_protocol(message));
            }
            SubscriptionEvent::DecisionsChanged {
                run_id,
                revision,
                mut decisions,
                ..
            } => {
                self.retain_decision_access(&run_id, &mut decisions);
                if self
                    .runs
                    .iter()
                    .find(|r| r.id == run_id)
                    .is_some_and(|existing| revision < existing.revision)
                {
                    return;
                }
                let prev_open = self
                    .open_decisions
                    .get(&run_id)
                    .cloned()
                    .unwrap_or_default();
                let mut stale_ids: Vec<DecisionId> = Vec::new();
                for summary in &decisions {
                    let loaded_mismatch =
                        self.loaded_decisions
                            .get(&summary.id)
                            .is_some_and(|loaded| {
                                loaded.open != summary.open
                                    || loaded.notes.len() != summary.note_count
                                    || loaded.resolved_option != summary.resolved_option
                            });
                    let prev_summary_changed = prev_open
                        .iter()
                        .find(|d| d.id == summary.id)
                        .is_some_and(|p| p != summary);
                    if loaded_mismatch || prev_summary_changed {
                        stale_ids.push(summary.id.clone());
                    }
                }
                for id in stale_ids {
                    self.mark_decision_stale(id);
                }
                let open: Vec<DecisionSummaryView> =
                    decisions.into_iter().filter(|d| d.open).collect();
                if open.is_empty() {
                    self.open_decisions.remove(&run_id);
                } else {
                    self.open_decisions.insert(run_id.clone(), open);
                }
                if self
                    .armed_confirmation
                    .as_ref()
                    .is_some_and(|arm| arm.run_id == run_id)
                {
                    self.invalidate_review_arm();
                }
            }
            SubscriptionEvent::RunDeleted { run_id, .. } => {
                // Tear-off handles are closed by the subscription pump caller when present.
                let _closed = self.apply_run_deleted(&run_id);
            }
            SubscriptionEvent::MergeQueueChanged { .. }
            | SubscriptionEvent::InitiativesChanged { .. }
            | SubscriptionEvent::ResyncRequired { .. } => {}
        }
    }

    /// Appends one voice entry to `run_id`, capping stream length cleanly.
    pub fn append_voice_entry(&mut self, run_id: RunId, entry: VoiceEntry) {
        let stream = self.voice_streams.entry(run_id).or_default();
        if let Some(cursor) = &entry.cursor {
            if let Some(current) = stream
                .iter_mut()
                .rev()
                .find(|row| row.cursor.as_ref().is_some_and(|c| c.same_call(cursor)))
            {
                if current
                    .cursor
                    .as_ref()
                    .is_some_and(|c| c.sequence() < cursor.sequence())
                {
                    current.kind = entry.kind;
                    current.text = entry.text;
                    current.cursor = entry.cursor;
                }
                return;
            }
            if stream.iter().rev().any(|row| {
                row.cursor
                    .as_ref()
                    .is_some_and(|end| end.covers(row.seq, cursor))
            }) {
                return;
            }
            if let Some(last) = stream.last_mut() {
                if last
                    .cursor
                    .as_ref()
                    .is_some_and(|end| cursor.continues_prose(end))
                    && entry.seq.saturating_sub(last.seq) < MAX_VOICE_ENTRIES_PER_RUN as u64
                {
                    last.text.push_str(&entry.text);
                    last.cursor = entry.cursor;
                    return;
                }
            }
        }
        stream.push(entry);
        if stream.len() > MAX_VOICE_ENTRIES_PER_RUN {
            let excess = stream.len() - MAX_VOICE_ENTRIES_PER_RUN;
            stream.drain(0..excess);
        }
    }

    /// Toggles expansion of a tool-call pill at `index` inside `run_id`'s voice stream.
    pub fn toggle_voice_tool_expanded(&mut self, run_id: &RunId, index: usize) {
        if let Some(entry) = self
            .voice_streams
            .get_mut(run_id)
            .and_then(|list| list.get_mut(index))
        {
            entry.expanded = !entry.expanded;
        }
    }

    /// Resets daemon-scoped runs, sessions, decisions, and tear-offs cleanly upon switching
    /// daemons so prior daemon sessions never leak into `Cmd+K` or armed confirmations.
    pub fn apply_daemon_switched(&mut self, daemon: DaemonOption) -> Vec<AnyWindowHandle> {
        let closed_handles: Vec<AnyWindowHandle> = self
            .torn_off_tabs
            .values()
            .filter_map(|t| t.window_handle)
            .collect();
        self.torn_off_tabs.clear();
        self.invalidate_review_arm();
        self.armed_migration_confirmation = None;
        self.active_daemon = daemon.clone();
        self.inbox = Default::default();
        self.resume_review = None;
        self.receipt_details = None;
        self.latency_ms = None;
        self.daemon_status = None;
        self.connected_role = None;
        self.maintenance_reason = None;
        self.migration_plan = None;
        self.migration_plan_error = None;
        self.start_preflight = None;
        self.start_run_asked = None;
        self.start_run_preflight_loading = false;
        self.start_run_error = None;
        self.init_preview = None;
        self.init_preview_loading = false;
        self.init_submitting = false;
        self.init_show_yaml = false;
        self.migration_applying = false;
        self.status_notice = None;
        self.pending_terminal_launch = None;
        self.last_committed_note = None;
        self.close_palette();
        self.palette_query.clear();
        self.palette_selected_index = 0;
        self.daemon_popover_open = false;
        self.context_menu_run = None;
        self.runs.clear();
        self.workflows.clear();
        self.projects.clear();
        self.workspace_picker = WorkspacePicker::default();
        self.start_correction = None;
        self.workspace_admin = WorkspaceAdminState::default();
        self.work_inbox = WorkInboxState::default();
        self.open_decisions.clear();
        self.loaded_decisions.clear();
        self.voice_streams.clear();
        self.file_trees.clear();
        self.cached_file_contents.clear();
        self.workflow_editors.clear();
        self.recent_workflows.clear();
        self.config_editors.clear();
        self.config_project = None;
        self.project_drafts.clear();
        self.config_scope_seq.clear();
        self.stale_decisions.clear();
        self.decision_invalidation_seq.clear();
        self.run_mutation_seq = 0;
        self.deleted_run_seqs.clear();
        self.created_run_seqs.clear();
        self.health_policy_off = None;
        self.pending_plan_jump = None;
        self.metrics_summary = None;
        self.knowledge_sources.clear();
        self.knowledge_hits.clear();
        self.knowledge_query.clear();
        self.knowledge_error = None;
        self.learning_proposals.clear();
        self.merge_queue = None;
        self.initiatives.clear();
        self.initiative_panel = InitiativePanelState::default();
        self.packs.clear();
        self.global_packs.clear();
        self.providers.clear();
        self.provider_models.clear();
        self.provider_probes.clear();
        self.start_probe = None;
        self.work_status_filter = None;
        self.needs_project_picker = false;
        self.focused_pane = FocusedPane::Center;
        self.bottom_dock_maximized = false;
        self.sessions.clear();
        self.session_tabs.clear();
        self.sessions.insert(
            OVERVIEW_SESSION_ID.to_string(),
            SessionContinuity::new(OVERVIEW_SESSION_ID),
        );
        self.active_session_id = OVERVIEW_SESSION_ID.to_string();
        if daemon.is_preview {
            self.load_preview_dataset();
        } else if daemon.is_unconfigured() {
            self.connection_state =
                ConnectionState::Disconnected("No remote server configured".to_string());
            self.operational_state = OperationalState::Normal;
        } else {
            self.open_inbox();
            self.connection_state = ConnectionState::Connecting;
            self.operational_state = OperationalState::Loading;
        }
        closed_handles
    }

    pub(crate) fn reset_start_readiness(&mut self) {
        self.sync_config_project();
        self.start_probe = None;
        self.start_preflight = None;
        self.start_run_asked = None;
        self.start_run_error = None;
        self.start_run_preflight_loading = false;
        self.start_run_optional_inputs_expanded = false;
        self.init_preview = None;
        self.init_preview_loading = false;
        self.init_show_yaml = false;
    }

    /// Switches drafts and discards readiness for the previous destination.
    pub fn select_workspace(&mut self, id: Option<String>, project: Option<String>) -> bool {
        if self.start_in_flight() || self.init_submitting || self.workspace_picker.saving {
            return false;
        }
        let project = match &id {
            None => None,
            Some(id) => {
                let Some(item) = self.workspace_picker.items.iter().find(|w| &w.id == id) else {
                    return false;
                };
                match project {
                    Some(p) if item.projects.contains(&p) => Some(p),
                    Some(_) => return false,
                    None if item.projects.len() == 1 => item.projects.first().cloned(),
                    None => None,
                }
            }
        };
        self.workspace_picker.selected = id;
        self.workspace_picker.project = project;
        self.workspace_picker.error = None;
        self.workspace_picker.draft = None;
        self.start_correction = None;
        self.reset_start_readiness();
        if !self.active_daemon.is_preview {
            self.workspace_picker.workflows.clear();
        }
        true
    }

    /// Classifies whether saving a new organization or workspace may activate server-wide
    /// project access checks across all projects (including unassigned ones).
    #[must_use]
    pub fn catalog_creation_notice(&self) -> WorkspaceCreationNotice {
        if !self.workspace_picker.items.is_empty() || !self.workspace_admin.organizations.is_empty()
        {
            return WorkspaceCreationNotice::Managed;
        }
        self.workspace_picker.creation_notice()
    }

    pub fn apply_workspace_list(
        &mut self,
        list: WorkspaceListResult,
        access_checks_enabled: Option<bool>,
    ) {
        self.apply_workspace_catalog(list, access_checks_enabled);
    }

    /// Applies a `workspace.list` catalog snapshot to both `workspace_admin` and
    /// `workspace_picker`, synchronizing permissions and revalidating active editors.
    pub fn apply_workspace_catalog(
        &mut self,
        catalog: WorkspaceListResult,
        access_checks_enabled: Option<bool>,
    ) {
        self.workspace_admin.workspaces = catalog.items.clone();
        self.workspace_admin.can_manage_workspaces = catalog.can_manage;
        self.workspace_admin.workspaces_error = None;
        self.workspace_picker.items = catalog.items;
        self.workspace_picker.can_manage = catalog.can_manage;
        self.workspace_picker.access_checks_enabled = if self.workspace_picker.items.is_empty() {
            access_checks_enabled
        } else {
            Some(true)
        };
        if !catalog.can_manage {
            self.workspace_picker.draft = None;
        }
        if !self.start_target_allows_run() {
            self.start_preflight = None;
            self.start_run_asked = None;
            self.init_preview = None;
        }
        self.work_inbox
            .submit_draft
            .reconcile_with_workspaces(&self.workspace_admin.workspaces);
        self.revalidate_workspace_and_work_permissions();
    }

    /// Revalidates workspace administration, Work Inbox, and initiative mutation permissions
    /// against the current daemon role, maintenance mode, and delegated scopes.
    pub fn revalidate_workspace_and_work_permissions(&mut self) {
        let role = self.connected_role;
        let in_maintenance = self.maintenance_reason.is_some();
        self.workspace_admin
            .revalidate_permissions(role, in_maintenance);
        self.work_inbox.revalidate_permissions(role, in_maintenance);
        self.initiative_panel
            .revalidate_permissions(role, in_maintenance);
    }

    /// Updates registered projects from `project.list` `"name=path"` items without dismissing
    /// an active Finder/Dock project picker (only explicit user selection dismisses it).
    pub fn apply_projects_list(&mut self, items: Vec<String>) {
        self.projects = items
            .into_iter()
            .filter_map(|raw| {
                let (name, path) = raw.split_once('=')?;
                Some(ProjectEntry {
                    name: name.to_string(),
                    path: path.to_string(),
                })
            })
            .collect();
    }

    /// Opens the `Cmd+K` palette scoped strictly to `origin`.
    pub fn open_palette_in(&mut self, origin: WindowOrigin) {
        self.palette_open = true;
        self.palette_window = Some(origin);
        self.palette_actions_open = false;
        self.palette_query.clear();
        self.palette_selected_index = 0;
    }

    /// Closes the `Cmd+K` palette across all windows.
    pub fn close_palette(&mut self) {
        self.palette_open = false;
        self.palette_window = None;
        self.palette_actions_open = false;
    }

    /// Returns `true` when the `Cmd+K` palette is open for `origin`.
    #[must_use]
    pub fn is_palette_open_in(&self, origin: WindowOrigin) -> bool {
        self.palette_open && self.palette_window.unwrap_or(WindowOrigin::Main) == origin
    }

    /// Canonical single toggle path for tearing off or re-docking a tab (`Cmd+Shift+O`
    /// and titlebar/pane buttons both call this exact method).
    pub fn toggle_tear_off(
        &mut self,
        explicit_tab: Option<EditorTab>,
        source: WindowOrigin,
    ) -> TearOffToggleOutcome {
        if let WindowOrigin::TearOff(id) = source {
            return match self.close_tear_off(id) {
                Some(closed) => TearOffToggleOutcome::Closed {
                    tear_off_id: id,
                    window_handle: closed.window_handle,
                },
                None => TearOffToggleOutcome::NothingToTearOff,
            };
        }

        let tab =
            explicit_tab.or_else(|| self.active_session().and_then(|s| s.active_tab()).cloned());
        let Some(tab) = tab else {
            return TearOffToggleOutcome::NothingToTearOff;
        };

        if let Some((&existing_id, _)) = self
            .torn_off_tabs
            .iter()
            .find(|(_, t)| t.session_id == self.active_session_id && t.tab.id == tab.id)
        {
            let closed = self.close_tear_off(existing_id);
            return TearOffToggleOutcome::Closed {
                tear_off_id: existing_id,
                window_handle: closed.and_then(|c| c.window_handle),
            };
        }

        let tear_off_id = self.next_tear_off_id;
        self.next_tear_off_id = self.next_tear_off_id.saturating_add(1);
        let session_id = self.active_session_id.clone();

        // Detach the tab from the main window's center tab strip while torn off so the
        // same tab is never duplicated simultaneously in main and tear-off windows.
        let mut original_index = 0usize;
        if let Some(session) = self.sessions.get_mut(&session_id) {
            if let Some(pos) = session.open_tabs.iter().position(|t| t.id == tab.id) {
                original_index = pos;
                session.close_tab(pos);
            }
            if session
                .split_right_tab
                .as_ref()
                .is_some_and(|t| t.id == tab.id)
            {
                session.split_right_tab = None;
            }
        }

        self.torn_off_tabs.insert(
            tear_off_id,
            TornOffTab {
                tear_off_id,
                session_id: session_id.clone(),
                tab: tab.clone(),
                original_index,
                window_handle: None,
            },
        );
        TearOffToggleOutcome::Open {
            tear_off_id,
            session_id,
            tab,
        }
    }

    /// Associates a created GPUI `AnyWindowHandle` with `tear_off_id`.
    /// Returns `false` if `tear_off_id` was already closed or removed while the window opened.
    pub fn register_tear_off_handle(&mut self, tear_off_id: u64, handle: AnyWindowHandle) -> bool {
        if let Some(entry) = self.torn_off_tabs.get_mut(&tear_off_id) {
            entry.window_handle = Some(handle);
            true
        } else {
            false
        }
    }

    /// Canonical tear-off close path (invoked by `Cmd+Shift+O`, button click, or native OS close).
    ///
    /// Returns the tab to its originating session pane at its prior slot and immediately
    /// disarms any Layer 2 confirmation or palette scoped to `WindowOrigin::TearOff(tear_off_id)`.
    pub fn close_tear_off(&mut self, tear_off_id: u64) -> Option<TornOffTab> {
        let removed = self.torn_off_tabs.remove(&tear_off_id)?;
        let origin = WindowOrigin::TearOff(tear_off_id);
        if self
            .armed_confirmation
            .as_ref()
            .is_some_and(|arm| arm.source_window == origin)
        {
            self.armed_confirmation = None;
        }
        if self
            .armed_migration_confirmation
            .as_ref()
            .is_some_and(|arm| arm.source_window == origin)
        {
            self.armed_migration_confirmation = None;
        }
        if self.palette_window == Some(origin) {
            self.close_palette();
        }
        let session = self
            .sessions
            .entry(removed.session_id.clone())
            .or_insert_with(|| SessionContinuity::new(removed.session_id.clone()));
        if let Some(existing_idx) = session
            .open_tabs
            .iter()
            .position(|t| t.id == removed.tab.id)
        {
            session.active_tab_index = existing_idx;
        } else {
            let insert_idx = removed.original_index.min(session.open_tabs.len());
            session.open_tabs.insert(insert_idx, removed.tab.clone());
            session.active_tab_index = insert_idx;
        }
        Some(removed)
    }

    /// Arms the Layer 2 confirmation modal for `(run_id, decision_id, option)` strictly scoped
    /// to `source_window`, current `review_rev`, and active daemon.
    ///
    /// Enforces `ReadOnly`, `dec.open`, and `dec.menu` offered checks identically across
    /// buttons, keyboard shortcuts, and OS menus.
    pub fn arm_confirmation(
        &mut self,
        run_id: RunId,
        decision_id: DecisionId,
        option: OptionId,
        source_window: WindowOrigin,
        now: Instant,
    ) {
        if let Err(reason) = self.can_arm_confirmation(&decision_id, &option) {
            self.say_about_decision(decision_id, DecisionWords::Refused(reason));
            return;
        }
        // What the place said before (a withheld option's reason, a refusal) is answered by the
        // confirmation the person opens now.
        self.decision_message
            .take_if(|message| message.decision_id == decision_id);
        let opened = self.opened_places_for_decision(&run_id, &decision_id);
        let (label, grant) = self
            .loaded_decisions
            .get(&decision_id)
            .and_then(|dec| dec.menu.iter().find(|m| m.option == option))
            .map_or((None, None), |m| (m.label.clone(), m.grant.clone()));

        let (
            unopened_places,
            note_count,
            consequence,
            to_node,
            next_round,
            max_rounds,
            next_nodes,
            next_task_count,
            settles_findings,
            note_routing,
            answered_questions,
            total_questions,
        ) = if let Some(dec) = self.loaded_decisions.get(&decision_id) {
            let mut places = vec!["summary".to_string()];
            if let Some(ref plan) = dec.plan {
                for t in &plan.tasks {
                    for ch in &t.changes {
                        places.push(ch.at.clone());
                    }
                }
            }
            for proof in dec.proof_files.keys() {
                places.push(proof.clone());
            }
            let mut seen_places = BTreeSet::new();
            let unopened: Vec<String> = places
                .into_iter()
                .filter(|p| !opened.contains(p) && seen_places.insert(p.clone()))
                .collect();

            let menu_entry = dec.menu.iter().find(|m| m.option == option);
            let to_node = menu_entry
                .and_then(|m| m.to_node.as_ref())
                .map(|n| n.as_str().to_string());
            let next_round = menu_entry.and_then(|m| m.next_round);
            let max_rounds = menu_entry.and_then(|m| m.max_rounds);
            let next_nodes: Vec<String> = menu_entry
                .map(|m| {
                    m.next_nodes
                        .iter()
                        .map(|n| n.as_str().to_string())
                        .collect()
                })
                .unwrap_or_default();
            let next_task_count = menu_entry.and_then(|m| m.next_task_count);
            let settles_findings = menu_entry
                .map(|m| m.settles_findings.clone())
                .unwrap_or_default();
            let note_routing = menu_entry
                .map(|m| m.note_routing.clone())
                .unwrap_or_default();

            let entry_desc = match (to_node.as_deref(), next_round, max_rounds, next_task_count) {
                (Some(to), Some(nr), Some(mr), _) => {
                    format!("Loops back to `{to}` for round {nr} of {mr}.")
                }
                (Some(to), Some(nr), None, _) => {
                    format!("Loops back to `{to}` for round {nr}.")
                }
                (Some(to), None, _, Some(count)) => {
                    let noun = if count == 1 { "task" } else { "tasks" };
                    format!("Proceeds to `{to}` with {count} {noun} queued.")
                }
                (Some(to), None, _, None) => {
                    format!("Proceeds to `{to}`.")
                }
                (None, _, _, Some(count)) => {
                    let noun = if count == 1 { "task" } else { "tasks" };
                    format!(
                        "Resolves `{}` with option `{}` ({count} {noun} queued).",
                        dec.node, option
                    )
                }
                (None, _, _, None) => {
                    format!("Resolves `{}` with option `{}`.", dec.node, option)
                }
            };

            let total_q = dec.questions.as_ref().map_or(0, |q| q.questions.len());
            let answered_q = if let Some(ref qdoc) = dec.questions {
                qdoc.questions
                    .iter()
                    .filter(|q| {
                        self.question_answer(&run_id, &decision_id, q.id.as_str())
                            .is_some_and(|v| !v.trim().is_empty())
                            || q.assumes.is_some()
                    })
                    .count()
            } else {
                0
            };

            (
                unopened,
                dec.notes.len(),
                crate::inbox::consequence(dec, option.as_str()).unwrap_or(entry_desc),
                to_node,
                next_round,
                max_rounds,
                next_nodes,
                next_task_count,
                settles_findings,
                note_routing,
                answered_q,
                total_q,
            )
        } else {
            (
                Vec::new(),
                0,
                format!(
                    "Resolves decision `{}` with option `{}`.",
                    short_decision_id(&decision_id),
                    option
                ),
                None,
                None,
                None,
                Vec::new(),
                None,
                BTreeMap::new(),
                Vec::new(),
                0,
                0,
            )
        };

        let expected_run_revision = self
            .runs
            .iter()
            .find(|r| r.id == run_id)
            .map(|r| r.revision);
        let consequence = label.clone().unwrap_or(consequence);
        let adjustment_text = self
            .sessions
            .get(run_id.as_str())
            .and_then(|session| {
                session
                    .adjustments
                    .get(&(decision_id.clone(), option.clone()))
            })
            .cloned()
            .or_else(|| grant.as_ref().map(|proposal| proposal.amount.clone()))
            .unwrap_or_default();
        self.armed_migration_confirmation = None;
        self.armed_confirmation = Some(ArmedConfirmation {
            run_id,
            decision_id,
            option,
            label,
            grant,
            refusal: None,
            source_window,
            review_rev: self.review_rev,
            expected_run_revision,
            daemon_id: self.active_daemon.id.clone(),
            armed_at: now,
            unopened_places,
            unopened_acknowledged: false,
            note_count,
            consequence,
            to_node,
            next_round,
            max_rounds,
            next_nodes,
            next_task_count,
            settles_findings,
            note_routing,
            answered_questions,
            total_questions,
            adjustment_text,
            submitting: false,
        });
    }

    /// Records that a person pressed `option`, which `decision_id` withholds, and says why. What
    /// withholds an option (the configuration `rebind` applies) can change while the decision
    /// waits and no event says so, so the caller reads the decision again; the fresh decision
    /// opens the confirmation if it offers the option. Returns whether to read it again.
    pub fn ask_withheld_option(
        &mut self,
        run_id: RunId,
        decision_id: DecisionId,
        option: OptionId,
        source_window: WindowOrigin,
    ) -> bool {
        if let Err(reason) = self.can_arm_confirmation(&decision_id, &option) {
            self.say_about_decision(decision_id.clone(), DecisionWords::Refused(reason));
        }
        let withheld = self.loaded_decisions.get(&decision_id).is_some_and(|dec| {
            dec.open && dec.menu.iter().any(|m| m.option == option && !m.offered)
        });
        if !withheld || self.is_read_only() || self.active_daemon.is_preview {
            return false;
        }
        self.asked_withheld = Some(AskedOption {
            run_id,
            decision_id,
            option,
            source_window,
        });
        true
    }

    /// Drops the press on a withheld option of `decision_id` when reading the decision again
    /// failed, so a later read opens nothing the person no longer waits for.
    pub fn forget_withheld_ask(&mut self, decision_id: &DecisionId) {
        if self
            .asked_withheld
            .as_ref()
            .is_some_and(|asked| &asked.decision_id == decision_id)
        {
            self.asked_withheld = None;
        }
    }

    /// Says `words` on the place of `decision_id`, in whichever window holds it, in place of
    /// what it said before.
    pub fn say_about_decision(&mut self, decision_id: DecisionId, words: DecisionWords) {
        self.decision_message = Some(DecisionMessage { decision_id, words });
    }

    /// What the place of `decision_id` says, if anything.
    #[must_use]
    pub fn decision_words(&self, decision_id: &DecisionId) -> Option<&DecisionWords> {
        self.decision_message
            .as_ref()
            .filter(|message| &message.decision_id == decision_id)
            .map(|message| &message.words)
    }

    /// The open decisions `origin` shows, which it reads again when it regains focus: the active
    /// tab and the split tab of the main window, or a tear-off's own tab. Empty unless the
    /// daemon is connected.
    #[must_use]
    pub fn open_decisions_shown_in(&self, origin: WindowOrigin) -> Vec<(RunId, DecisionId)> {
        if self.connection_state != ConnectionState::Connected {
            return Vec::new();
        }
        let tabs: Vec<&EditorTab> = match origin {
            WindowOrigin::Main => self
                .active_session()
                .map(|session| {
                    session
                        .active_tab()
                        .into_iter()
                        .chain(session.split_right_tab.as_ref())
                        .collect()
                })
                .unwrap_or_default(),
            WindowOrigin::TearOff(id) => self
                .torn_off_tabs
                .get(&id)
                .map(|torn| &torn.tab)
                .into_iter()
                .collect(),
        };
        let mut shown: Vec<(RunId, DecisionId)> = Vec::new();
        for tab in tabs {
            if let TabKind::PlanReview {
                run_id,
                decision_id,
            } = &tab.kind
            {
                let open = self
                    .loaded_decisions
                    .get(decision_id)
                    .is_some_and(|dec| dec.open);
                let pair = (run_id.clone(), decision_id.clone());
                if open && !shown.contains(&pair) {
                    shown.push(pair);
                }
            }
        }
        shown
    }

    /// Updates optional adjustment instructions attached to an armed confirmation.
    pub fn set_confirmation_adjustment_text(&mut self, text: String) {
        if let Some(ref mut arm) = self.armed_confirmation {
            // Keep a refused grant on the open form. A fresh grant starts at its own proposal.
            if let (None, Some(session)) = (&arm.grant, self.sessions.get_mut(arm.run_id.as_str()))
            {
                session
                    .adjustments
                    .insert((arm.decision_id.clone(), arm.option.clone()), text.clone());
            }
            arm.adjustment_text = text;
        }
    }

    /// Marks the currently armed confirmation as submitting to prevent duplicate RPCs.
    pub fn begin_submit_confirmation(&mut self) -> bool {
        if let Some(ref mut arm) = self.armed_confirmation {
            if arm.submitting {
                return false;
            }
            arm.submitting = true;
            arm.refusal = None;
            return true;
        }
        false
    }

    /// Clears the in-flight submitting guard when a live `decision.resolve` RPC fails.
    pub fn cancel_submit_confirmation(&mut self) {
        if let Some(ref mut arm) = self.armed_confirmation {
            arm.submitting = false;
        }
    }

    /// The engine refused the confirmation sent for `decision_id`: it stays armed as the person
    /// left it, with the engine's `words` at its field, and the decision stays open until the
    /// caller reads it again. Returns `false` when no confirmation of that decision is armed, so
    /// the caller says the words on the decision's place.
    pub fn refuse_submitted_confirmation(
        &mut self,
        decision_id: &DecisionId,
        words: String,
    ) -> bool {
        match self.armed_confirmation.as_mut() {
            Some(arm) if &arm.decision_id == decision_id => {
                arm.submitting = false;
                arm.refusal = Some(words);
                true
            }
            Some(_) | None => false,
        }
    }

    /// Toggles the unopened-places acknowledgment checkbox on the armed confirmation.
    pub fn toggle_unopened_acknowledged(&mut self) {
        if let Some(ref mut arm) = self.armed_confirmation {
            arm.unopened_acknowledged = !arm.unopened_acknowledged;
        }
    }

    /// Dismisses any armed confirmation cleanly.
    pub fn disarm_confirmation(&mut self) {
        self.armed_confirmation = None;
    }

    /// Arms Layer 2 confirmation for applying `items` via `migration.apply`, scoped strictly
    /// to `source_window` and the active daemon.
    pub fn arm_migration_confirmation(
        &mut self,
        items: Vec<PendingMigrationView>,
        include_advisory: bool,
        source_window: WindowOrigin,
        now: Instant,
    ) {
        if !self.is_admin() {
            self.status_notice = Some(StatusNotice {
                message: "Administrator role is required to apply migrations.".to_string(),
                is_error: true,
            });
            return;
        }
        if self.migration_applying || items.is_empty() {
            return;
        }
        let mut expected_revisions = BTreeMap::new();
        for item in &items {
            if let Some(ref rev) = item.expected_revision {
                expected_revisions.insert(item.id.clone(), rev.clone());
            }
        }
        self.armed_confirmation = None;
        self.armed_migration_confirmation = Some(ArmedMigrationConfirmation {
            items,
            include_advisory,
            expected_revisions,
            source_window,
            daemon_id: self.active_daemon.id.clone(),
            armed_at: now,
            submitting: false,
        });
    }

    /// Dismisses any armed migration confirmation cleanly.
    pub fn disarm_migration_confirmation(&mut self) {
        self.armed_migration_confirmation = None;
    }

    /// Marks the armed migration confirmation as submitting to prevent duplicate RPCs.
    pub fn begin_submit_migration_confirmation(&mut self) -> bool {
        if let Some(ref mut arm) = self.armed_migration_confirmation {
            if arm.submitting {
                return false;
            }
            arm.submitting = true;
            return true;
        }
        false
    }

    /// Clears the in-flight submitting guard when a live `migration.apply` RPC fails.
    pub fn cancel_submit_migration_confirmation(&mut self) {
        if let Some(ref mut arm) = self.armed_migration_confirmation {
            arm.submitting = false;
        }
    }

    /// Enforces Layer 2 safety invariants before allowing `migration.apply`.
    pub fn can_submit_migration_confirmation(
        &self,
        active_window: WindowOrigin,
        dialog_focused: bool,
        is_repeat: bool,
        now: Instant,
    ) -> Result<&ArmedMigrationConfirmation, ConfirmationBlockReason> {
        let Some(ref arm) = self.armed_migration_confirmation else {
            return Err(ConfirmationBlockReason::NotArmed);
        };
        if !self.is_admin() {
            return Err(ConfirmationBlockReason::ReadOnlyAccess);
        }
        if arm.submitting || self.migration_applying {
            return Err(ConfirmationBlockReason::AlreadySubmitting);
        }
        if arm.daemon_id != self.active_daemon.id {
            return Err(ConfirmationBlockReason::DaemonSwitched);
        }
        if active_window != arm.source_window {
            return Err(ConfirmationBlockReason::WrongSourceWindow);
        }
        if !dialog_focused {
            return Err(ConfirmationBlockReason::FocusOutsideDialog);
        }
        if is_repeat {
            return Err(ConfirmationBlockReason::KeyRepeatIgnored);
        }
        if now.saturating_duration_since(arm.armed_at)
            < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
        {
            return Err(ConfirmationBlockReason::ArmLockActive);
        }
        Ok(arm)
    }

    /// Advances `review_rev` and immediately dismisses any armed confirmation (called on
    /// note edits, answer edits, decision revisions, or daemon switches).
    pub fn invalidate_review_arm(&mut self) {
        self.review_rev = self.review_rev.saturating_add(1);
        self.armed_confirmation = None;
    }

    /// Enforces all confirmation safety invariants before allowing `decision.resolve`.
    pub fn can_submit_confirmation(
        &self,
        active_window: WindowOrigin,
        dialog_focused: bool,
        is_repeat: bool,
        now: Instant,
    ) -> Result<&ArmedConfirmation, ConfirmationBlockReason> {
        let Some(ref arm) = self.armed_confirmation else {
            return Err(ConfirmationBlockReason::NotArmed);
        };
        if !self.online() || !self.can_answer_decision(&arm.decision_id) {
            return Err(ConfirmationBlockReason::ReadOnlyAccess);
        }
        if arm.submitting || self.migration_applying {
            return Err(ConfirmationBlockReason::AlreadySubmitting);
        }
        if let Some(dec) = self.loaded_decisions.get(&arm.decision_id) {
            if !dec.open {
                return Err(ConfirmationBlockReason::DecisionClosed);
            }
            if !dec.menu.is_empty() && !dec.menu.iter().any(|m| m.option == arm.option && m.offered)
            {
                return Err(ConfirmationBlockReason::OptionNotOffered);
            }
        }
        if arm.daemon_id != self.active_daemon.id {
            return Err(ConfirmationBlockReason::DaemonSwitched);
        }
        if arm.review_rev != self.review_rev {
            return Err(ConfirmationBlockReason::StaleReviewRevision);
        }
        if let Some(expected_rev) = arm.expected_run_revision {
            if self
                .runs
                .iter()
                .find(|r| r.id == arm.run_id)
                .is_some_and(|r| r.revision != expected_rev)
            {
                return Err(ConfirmationBlockReason::StaleReviewRevision);
            }
        }
        if active_window != arm.source_window {
            return Err(ConfirmationBlockReason::WrongSourceWindow);
        }
        if !dialog_focused {
            return Err(ConfirmationBlockReason::FocusOutsideDialog);
        }
        if is_repeat {
            return Err(ConfirmationBlockReason::KeyRepeatIgnored);
        }
        if now.saturating_duration_since(arm.armed_at)
            < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS)
        {
            return Err(ConfirmationBlockReason::ArmLockActive);
        }
        if !arm.unopened_places.is_empty() && !arm.unopened_acknowledged {
            return Err(ConfirmationBlockReason::UnopenedNotAcknowledged);
        }
        if self.option_requires_questions(&arm.decision_id, &arm.option)
            && !self
                .unanswered_required_questions(&arm.run_id, &arm.decision_id)
                .is_empty()
        {
            return Err(ConfirmationBlockReason::UnansweredRequiredQuestions);
        }
        Ok(arm)
    }

    /// Returns `true` when submitting `option` on `decision_id` must satisfy all required questions.
    #[must_use]
    pub fn option_requires_questions(&self, decision_id: &DecisionId, option: &OptionId) -> bool {
        let Some(dec) = self.loaded_decisions.get(decision_id) else {
            return false;
        };
        if dec.questions.is_none() {
            return false;
        }
        if dec.kind == yunta_domain::event::DecisionKind::Questions {
            return true;
        }
        let is_loopback = dec
            .menu
            .iter()
            .find(|m| &m.option == option)
            .is_some_and(|m| m.next_round.is_some())
            || option.as_str() == "adjust";
        !is_loopback
    }

    /// Adjusts left dock width within clamped bounds.
    pub fn resize_left_dock(&mut self, width: f32) {
        self.left_dock_px = width.clamp(MIN_LEFT_DOCK_PX, MAX_LEFT_DOCK_PX);
        self.persist_geometry();
    }

    /// Adjusts right dock width within clamped bounds.
    pub fn resize_right_dock(&mut self, width: f32) {
        self.right_dock_px = width.clamp(MIN_RIGHT_DOCK_PX, MAX_RIGHT_DOCK_PX);
        self.persist_geometry();
    }

    /// Adjusts bottom terminal dock height within clamped bounds.
    pub fn resize_bottom_dock(&mut self, height: f32) {
        self.bottom_dock_px = height.clamp(MIN_BOTTOM_DOCK_PX, MAX_BOTTOM_DOCK_PX);
        self.persist_geometry();
    }

    /// Cycles the active theme mode and persists the choice.
    pub fn cycle_theme(&mut self, appearance: gpui::WindowAppearance) {
        let next = self.theme.mode.next();
        self.theme.set_mode(next, appearance);
        self.persist_geometry();
    }

    /// Applies asynchronously scanned worktree files for `session_id`, discarding stale
    /// completions for deleted sessions or superseded worktrees.
    pub fn apply_scanned_worktree_files(
        &mut self,
        session_id: String,
        scanned_root: &Path,
        files: Vec<WorktreeFileEntry>,
    ) {
        if session_id != OVERVIEW_SESSION_ID && !self.sessions.contains_key(&session_id) {
            return;
        }
        if let Some(expected_root) = self.worktree_for_session(&session_id) {
            if expected_root != scanned_root {
                return;
            }
        }
        self.file_trees.insert(session_id, files);
    }

    /// Synchronously scans the active local worktree (used in deterministic tests; live UI
    /// updates scan off-thread via `DaemonConnection::refresh_worktree_files`).
    pub fn refresh_active_worktree_files(&mut self) {
        if self.active_daemon.is_preview || self.active_daemon.is_remote {
            return;
        }
        let Some(root) = self.active_local_worktree() else {
            return;
        };
        let key = self.active_session_id.clone();
        let files = scan_worktree_files(&root);
        self.file_trees.insert(key, files);
    }

    /// Performs live `nucleo-matcher` fuzzy matching across Sessions, Decisions, Worktree
    /// Files, Workflows, and Workstation Commands, producing right-pane preview content.
    #[must_use]
    pub fn search_palette(&self, query: &str) -> Vec<PaletteItem> {
        let mut candidates = Vec::new();

        for run in &self.runs {
            let short = run.id.short_id();
            let title = run
                .request
                .clone()
                .unwrap_or_else(|| format!("{} run r/{short}", run.workflow));
            let state_text = format_run_status(run.status);
            let mut preview_lines = Vec::new();
            preview_lines.push(format!("Workflow: {} | State: {state_text}", run.workflow));
            if let Some(ref br) = run.branch {
                preview_lines.push(format!("Branch: {br}"));
            }
            if let Some(stream) = self.voice_streams.get(&run.id) {
                for entry in stream.iter().rev().take(6).rev() {
                    preview_lines.push(entry.text.clone());
                }
            }
            if let Some(files) = self.file_trees.get(run.id.as_str()) {
                for f in files.iter().take(4) {
                    preview_lines.push(format!("{} {}", f.status.letter(), f.path));
                }
            }
            candidates.push(PaletteItem {
                id: format!("session:{}", run.id),
                group: PaletteGroup::Sessions,
                title,
                subtitle: format!("r/{short} - {}", run.workflow),
                accessory: state_text.to_string(),
                match_indices: Vec::new(),
                preview_title: format!("Run r/{short}"),
                preview_lines,
                target: PaletteTarget::SwitchSession(run.id.as_str().to_string()),
            });
        }

        for (run_id, dec) in self.all_open_decisions() {
            let loaded = self.loaded_decisions.get(&dec.id);
            let question = loaded
                .map(|d| d.question.clone())
                .unwrap_or_else(|| format!("Decision at {}", dec.node));
            let mut preview_lines = vec![question.clone()];
            if let Some(d) = loaded {
                if let Some(ref plan) = d.plan {
                    preview_lines.push(plan.summary.clone());
                    preview_lines.push(format!("Tasks: {}", plan.tasks.len()));
                }
                preview_lines.push(format!("Notes: {}", d.notes.len()));
            }
            candidates.push(PaletteItem {
                id: format!("decision:{}", dec.id),
                group: PaletteGroup::Decisions,
                title: question,
                subtitle: format!("r/{} - {}", run_id.short_id(), dec.node),
                accessory: "Waiting".to_string(),
                match_indices: Vec::new(),
                preview_title: format!("Decision {}", dec.node),
                preview_lines,
                target: PaletteTarget::OpenDecision {
                    run_id,
                    decision_id: dec.id,
                },
            });
        }

        for section in FactorySection::ALL {
            if section == FactorySection::StartRun && !self.can_open_start_form() {
                continue;
            }
            let shortcut = match section {
                FactorySection::Inbox => format!("{PRIMARY_MOD_LABEL}+I"),
                FactorySection::Settings => format!("{PRIMARY_MOD_LABEL}+,"),
                FactorySection::StartRun => format!("{PRIMARY_MOD_LABEL}+N"),
                FactorySection::Migrations if self.maintenance_reason.is_some() => {
                    "Maintenance".to_string()
                }
                _ => "View".to_string(),
            };
            let mut preview_lines = vec![section.subtitle().to_string()];
            if section == FactorySection::Migrations {
                if let Some(ref reason) = self.maintenance_reason {
                    preview_lines.push(format!("Maintenance: {reason}"));
                }
                if let Some(ref plan) = self.migration_plan {
                    let count = plan.items.len();
                    let noun = if count == 1 { "item" } else { "items" };
                    preview_lines.push(format!("Pending migrations: {count} {noun}"));
                }
            } else {
                preview_lines.push(
                    "Opens as a native workstation tab (tearable via Cmd/Ctrl+Shift+O)."
                        .to_string(),
                );
            }
            let slug = section.label().to_ascii_lowercase().replace(' ', "-");
            candidates.push(PaletteItem {
                id: format!("view:{slug}"),
                group: PaletteGroup::Views,
                title: section.label().to_string(),
                subtitle: section.subtitle().to_string(),
                accessory: shortcut,
                match_indices: Vec::new(),
                preview_title: format!("{} View", section.label()),
                preview_lines,
                target: PaletteTarget::OpenFactoryView(section),
            });
        }

        if let Some(files) = self.file_trees.get(&self.active_session_id) {
            let active_worktree = self.worktree_for_session(&self.active_session_id);
            for f in files {
                let preview_lines = active_worktree
                    .as_deref()
                    .and_then(|wt| {
                        let key = Self::scoped_file_cache_key(Some(wt), &f.path);
                        self.cached_file_contents.get(&key)
                    })
                    .or_else(|| {
                        if active_worktree.is_none() || self.active_daemon.is_preview {
                            self.cached_file_contents.get(&f.path)
                        } else {
                            None
                        }
                    })
                    .map(|body| {
                        body.lines()
                            .take(MAX_PALETTE_PREVIEW_LINES)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_else(|| vec![format!("File: {}", f.path)]);
                candidates.push(PaletteItem {
                    id: format!("file:{}", f.path),
                    group: PaletteGroup::Files,
                    title: f.path.clone(),
                    subtitle: format!("+{} -{}", f.additions, f.deletions),
                    accessory: f.status.letter().to_string(),
                    match_indices: Vec::new(),
                    preview_title: f.path.clone(),
                    preview_lines,
                    target: PaletteTarget::OpenFile(f.path.clone()),
                });
            }
        }

        for wf in self.workflow_catalog() {
            candidates.push(PaletteItem {
                id: format!("workflow:{}", wf.name),
                group: PaletteGroup::Workflows,
                title: format!("{}.yaml", wf.name),
                subtitle: wf.description.clone(),
                accessory: format!("{} nodes", wf.node_count),
                match_indices: Vec::new(),
                preview_title: format!("Workflow {}", wf.name),
                preview_lines: vec![wf.description.clone(), format!("Nodes: {}", wf.node_count)],
                target: PaletteTarget::OpenWorkflow(wf.name.clone()),
            });
        }

        let mut commands: Vec<(&str, &str, String, PaletteCommand)> = vec![
            (
                "Toggle Left Dock",
                "Show or hide Sessions and Files",
                format!("{PRIMARY_MOD_LABEL}+B"),
                PaletteCommand::ToggleLeftDock,
            ),
            (
                "Toggle Agent Dock",
                "Show or hide right agent voice stream",
                format!("Alt+{PRIMARY_MOD_LABEL}+B"),
                PaletteCommand::ToggleRightDock,
            ),
            (
                "Toggle Embedded Terminal",
                "Show or hide worktree PTY shell",
                "Ctrl+`".to_string(),
                PaletteCommand::ToggleTerminal,
            ),
            (
                "Tear Off / Re-dock Active Tab",
                "Move active tab into its own native window",
                format!("{PRIMARY_MOD_LABEL}+Shift+O"),
                PaletteCommand::ToggleTearOff,
            ),
            (
                "Split Pane Right",
                "Open active tab beside current buffer",
                format!("{PRIMARY_MOD_LABEL}+\\"),
                PaletteCommand::SplitRight,
            ),
            (
                "Cycle Color Theme",
                "Switch System, Dark, Light, HC Dark, HC Light",
                format!("{PRIMARY_MOD_LABEL}+Shift+T"),
                PaletteCommand::CycleTheme,
            ),
            (
                "Refresh Daemon State",
                "Reload runs, projects, and workflows",
                format!("{PRIMARY_MOD_LABEL}+R"),
                PaletteCommand::RefreshDaemon,
            ),
            (
                "Reset UI Zoom",
                "Return workstation density to 100%",
                format!("{PRIMARY_MOD_LABEL}+0"),
                PaletteCommand::ResetZoom,
            ),
        ];

        if self.active_daemon.is_preview {
            commands.extend([
                (
                    "State: Normal",
                    "Switch operational preview state to normal",
                    "preview".to_string(),
                    PaletteCommand::SetStateNormal,
                ),
                (
                    "State: Empty",
                    "Preview calm empty workstation state",
                    "preview".to_string(),
                    PaletteCommand::SetStateEmpty,
                ),
                (
                    "State: Loading",
                    "Preview skeleton loading workstation state",
                    "preview".to_string(),
                    PaletteCommand::SetStateLoading,
                ),
                (
                    "State: Error",
                    "Preview daemon disconnect error state",
                    "preview".to_string(),
                    PaletteCommand::SetStateError,
                ),
                (
                    "State: Read-only",
                    "Preview RBAC read-only observer state",
                    "preview".to_string(),
                    PaletteCommand::SetStateReadOnly,
                ),
                (
                    "State: Round 3",
                    "Preview round 3 revision notice state",
                    "preview".to_string(),
                    PaletteCommand::SetStateRound3,
                ),
                (
                    "State: Policy Off",
                    "Preview organization policy-disabled notice",
                    "preview".to_string(),
                    PaletteCommand::SetStatePolicyOff,
                ),
            ]);
        }

        for (title, subtitle, shortcut, cmd) in commands {
            candidates.push(PaletteItem {
                id: format!("cmd:{title}"),
                group: PaletteGroup::Commands,
                title: title.to_string(),
                subtitle: subtitle.to_string(),
                accessory: shortcut.clone(),
                match_indices: Vec::new(),
                preview_title: title.to_string(),
                preview_lines: vec![subtitle.to_string(), format!("Shortcut: {shortcut}")],
                target: PaletteTarget::RunCommand(cmd),
            });
        }

        let trimmed = query.trim();
        if trimmed.is_empty() {
            return candidates;
        }

        let mut matcher = Matcher::new(Config::DEFAULT);
        let pattern = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, PaletteItem)> = Vec::new();

        for mut item in candidates {
            let haystack_str = format!("{} {}", item.title, item.subtitle);
            buf.clear();
            let haystack = Utf32Str::new(&haystack_str, &mut buf);
            let mut indices = Vec::new();
            if let Some(score) = pattern.indices(haystack, &mut matcher, &mut indices) {
                let title_len = item.title.chars().count() as u32;
                item.match_indices = indices.into_iter().filter(|&i| i < title_len).collect();
                scored.push((score, item));
            }
        }

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
        scored.into_iter().map(|(_, item)| item).collect()
    }
}

/// Builds a decision-scoped key for structured question answers inside `SessionContinuity`.
#[must_use]
pub fn scoped_question_key(decision_id: &DecisionId, question_id: &str) -> String {
    format!("{decision_id}:{question_id}")
}

/// Returns the trailing 6 characters of a [`DecisionId`] for compact UI labels.
#[must_use]
pub fn short_decision_id(id: &DecisionId) -> &str {
    let s = id.as_str();
    let skip = s.len().saturating_sub(6);
    s.get(skip..).unwrap_or(s)
}

/// Show report coverage beside spending, including after a partial review.
pub(crate) fn format_run_progress(run: &RunView) -> String {
    let (done, required) = run.review_progress();
    let reviews = if required > 0 {
        format!("Reviews {done}/{required} | ")
    } else {
        String::new()
    };
    let (live, reserved) = run.pending_tokens();
    let available = run
        .available_tokens()
        .map_or_else(|| "unlimited".into(), |n| n.to_string());
    format!(
        "{reviews}{} weighted tokens | {live} live | {reserved} reserved | {available} available",
        run.usage.weighted_tokens
    )
}

/// Returns a concise English status string for a protocol [`RunStatus`].
#[must_use]
pub const fn format_run_status(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "Running",
        RunStatus::Waiting => "Waiting",
        RunStatus::Stopped => "Stopped",
        RunStatus::Finished => "Finished",
        RunStatus::Closed => "Closed",
    }
}

/// Semantic state glyph shared across sessions, titlebar tabs, and popovers.
#[must_use]
pub const fn run_status_glyph(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Waiting => "◆",
        RunStatus::Running => "●",
        RunStatus::Stopped => "■",
        RunStatus::Finished => "✓",
        RunStatus::Closed => "×",
    }
}

fn populate_default_session_tabs(session: &mut SessionContinuity, run: &RunView) {
    if let Some(open_dec) = run.decisions.iter().find(|d| d.open) {
        session.open_or_focus_tab(EditorTab::plan_review(
            run.id.clone(),
            open_dec.id.clone(),
            format!("Review · {}", open_dec.node),
        ));
    }
    session.open_or_focus_tab(EditorTab::session(run));
    if run.decisions.iter().any(|d| d.open) {
        session.active_tab_index = 0;
    }
}

fn read_worktree_file_preview(worktree: Option<&Path>, rel_path: &str) -> Option<String> {
    let base = worktree?;
    let candidate = if Path::new(rel_path).is_absolute() {
        PathBuf::from(rel_path)
    } else {
        base.join(rel_path)
    };
    let canonical_base = std::fs::canonicalize(base).ok()?;
    let canonical_file = std::fs::canonicalize(candidate).ok()?;
    if !canonical_file.starts_with(&canonical_base) || !canonical_file.is_file() {
        return None;
    }
    let file = std::fs::File::open(&canonical_file).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_FILE_PREVIEW_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Walks `root` bounded by `MAX_SCANNED_WORKTREE_DIRS` and `MAX_SCANNED_WORKTREE_FILES`
/// without following symlinks, returning sorted [`WorktreeFileEntry`] items.
#[must_use]
pub fn scan_worktree_files(root: &Path) -> Vec<WorktreeFileEntry> {
    let mut out: Vec<WorktreeFileEntry> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited_dirs = 0usize;
    while let Some(dir) = stack.pop() {
        if visited_dirs >= MAX_SCANNED_WORKTREE_DIRS {
            break;
        }
        visited_dirs += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if out.len() >= MAX_SCANNED_WORKTREE_FILES {
                out.sort_by(|a, b| a.path.cmp(&b.path));
                return out;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || matches!(name, "target" | "node_modules" | "dist") {
                continue;
            }
            // Never follow symlinks so directory symlink cycles cannot loop indefinitely.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(WorktreeFileEntry {
                    path: rel,
                    status: WorktreeFileStatus::Unmodified,
                    additions: 0,
                    deletions: 0,
                });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Formats a protocol [`MigrationDomain`] as a lowercase label for cards and confirmation sheets.
#[must_use]
pub fn format_migration_domain(domain: MigrationDomain) -> &'static str {
    match domain {
        MigrationDomain::StoreSchema => "store schema",
        MigrationDomain::StoreProjections => "store projections",
        MigrationDomain::PolicyState => "policy state",
        MigrationDomain::ConfigYaml => "config yaml",
        MigrationDomain::WorkflowYaml => "workflow yaml",
        MigrationDomain::PacksLock => "packs lock",
    }
}

/// Formats a protocol [`MigrationRisk`] as a lowercase label for cards and confirmation sheets.
#[must_use]
pub fn format_migration_risk(risk: MigrationRisk) -> &'static str {
    match risk {
        MigrationRisk::DerivedRebuild => "derived rebuild",
        MigrationRisk::SchemaRepair => "schema repair",
        MigrationRisk::PolicyReset => "policy reset",
        MigrationRisk::UserFileEdit => "user file edit",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reached by: `crates/render/src/voice.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn simultaneous_tool_results_keep_the_open_row_and_do_not_consume_intervening_frames() {
        let mut store = preview_store();
        let run_id = RunId::example();
        let frame = |seq, id, kind: &str| {
            VoiceEntry::from_protocol(VoiceMessage {
                run_id: run_id.clone(),
                session_id: yunta_domain::id::SessionId::example(),
                seq,
                turn: Some(1),
                kind: kind.into(),
                text: "check".into(),
                tool_call: Some(Box::new(yunta_protocol::views::ToolCallView {
                    id,
                    name: "Bash".into(),
                    command: Some(format!("test {id}")),
                    result: Some(format!("output {id}")),
                    duration_ms: Some(860),
                    ..Default::default()
                })),
            })
        };
        store.append_voice_entry(run_id.clone(), frame(1, 1, "tool_started"));
        store.toggle_voice_tool_expanded(&run_id, 0);
        for (seq, id, kind) in [
            (2, 2, "tool_started"),
            (4, 1, "tool_finished"),
            (3, 2, "tool_error"),
            (1, 1, "tool_started"),
        ] {
            store.append_voice_entry(run_id.clone(), frame(seq, id, kind));
        }
        let entries = store
            .voice_streams
            .get(&run_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        assert!(matches!(entries,[first,second] if first.expanded
            && matches!(&first.kind,VoiceEntryKind::ToolCall{status,duration,output,..} if status=="finished" && duration.as_deref()==Some("860 ms") && output.contains("output 1"))
            && matches!(&second.kind,VoiceEntryKind::ToolCall{status,output,..} if status=="failed" && output.contains("output 2"))));
    }

    #[test]
    fn tool_activity_preserves_phase_and_never_assumes_success() {
        for (kind, text, expected) in [
            ("tool", "build (error): broken", "failed"),
            ("tool", "build (started)", "running"),
            ("tool", "build", "unknown"),
            ("tool_error", "build (finished)", "failed"),
            ("tool_finished", "build", "finished"),
        ] {
            let row = VoiceEntry::from_protocol(VoiceMessage {
                run_id: RunId::example(),
                session_id: yunta_domain::id::SessionId::example(),
                seq: 1,
                tool_call: None,
                turn: Some(1),
                kind: kind.into(),
                text: text.into(),
            });
            assert!(matches!(row.kind,VoiceEntryKind::ToolCall{status,..} if status==expected));
        }
    }

    fn preview_store() -> DesktopStore {
        let opt = DaemonOption {
            id: "preview".to_string(),
            label: "preview".to_string(),
            is_remote: false,
            is_preview: true,
        };
        DesktopStore::new(
            opt.clone(),
            vec![opt],
            PersistedWorkspaceGeometry::default(),
            None,
        )
    }

    #[test]
    fn failed_steer_stays_with_the_original_visit_after_an_agent_switch() {
        let mut store = preview_store();
        let run = store.runs[0].id.clone();
        store.switch_session(run.as_str());
        let sender = (yunta_domain::id::SessionId::example(), 1);
        let other = (sender.0.clone(), 2);
        store.select_agent(&run, sender.clone());
        let mut sent = VoiceEntry::steer(1, "Check the cap");
        sent.source = Some(sender.0.clone());
        store.append_voice_entry(run.clone(), sent);
        store.select_agent(&run, other.clone());
        store.rollback_optimistic_steer(&run, &sender, 1, "Check the cap");
        let active = store.active_session().unwrap();
        assert_eq!(active.live_target, Some(other));
        assert!(active.steer_draft.is_empty());
        let notice = store.voice_streams[&run].last().expect("rejected message");
        assert!(matches!(notice.kind, VoiceEntryKind::SystemNotice));
        assert!(notice.text.contains("Check the cap"));
    }

    #[test]
    fn session_continuity_preserves_open_file_scroll_cursor_and_drafts_across_switches_and_pushes()
    {
        let mut store = preview_store();
        assert_eq!(store.runs.len(), 2);
        let first_id = store.runs.first().expect("run 1").id.as_str().to_string();
        let second_id = store.runs.get(1).expect("run 2").id.as_str().to_string();

        store.switch_session(&first_id);
        store.open_file_tab("src/retry.rs".to_string(), Some(42));
        store.set_scroll_and_cursor(240, 42, 12);
        store.set_steer_draft("Verify 429 Retry-After cap".to_string());
        store.set_note_draft(
            "42-43@src/retry.rs".to_string(),
            "Does 30s apply to 429?".to_string(),
        );

        store.switch_session(&second_id);
        assert_ne!(store.active_session_id, first_id);

        // Live push updating the first run must never clobber its saved continuity.
        let mut updated = store.runs.first().expect("run 1").clone();
        updated.revision += 1;
        store.apply_run_update(updated);

        store.switch_session(&first_id);
        let restored = store.active_session().expect("restored session");
        assert_eq!(restored.open_file.as_deref(), Some("src/retry.rs"));
        assert_eq!(restored.scroll_offset, 240);
        assert_eq!(restored.cursor_line, 42);
        assert_eq!(restored.cursor_col, 12);
        assert_eq!(restored.steer_draft, "Verify 429 Retry-After cap");
        assert_eq!(
            restored
                .note_drafts
                .get("42-43@src/retry.rs")
                .map(String::as_str),
            Some("Does 30s apply to 429?")
        );
    }

    #[test]
    fn canonical_tearoff_close_disarms_tearoff_confirmation_and_gates_enforce_all_safety_rules() {
        let mut store = preview_store();
        let run = store.runs.first().expect("waiting run").clone();
        let dec = run.decisions.first().expect("open decision").clone();
        let approve = OptionId::parse("approve").expect("option id");

        let tab_before = store
            .active_session()
            .and_then(|s| s.active_tab())
            .expect("active tab")
            .id
            .clone();
        let outcome = store.toggle_tear_off(None, WindowOrigin::Main);
        let tear_off_id = match outcome {
            TearOffToggleOutcome::Open { tear_off_id, .. } => tear_off_id,
            other => panic!("expected tear-off open, got {other:?}"),
        };
        assert!(
            !store
                .active_session()
                .expect("session")
                .open_tabs
                .iter()
                .any(|t| t.id == tab_before),
            "torn-off tab must detach from the main tab strip while torn off"
        );

        let t0 = Instant::now();
        store.arm_confirmation(
            run.id.clone(),
            dec.id.clone(),
            approve.clone(),
            WindowOrigin::TearOff(tear_off_id),
            t0,
        );
        let armed = store.armed_confirmation.as_ref().expect("armed");
        assert_eq!(armed.next_task_count, Some(2));
        assert!(!armed.next_nodes.is_empty());
        assert!(!armed.note_routing.is_empty());

        // 1. Focus outside dialog or wrong window must fail.
        let after_lock = t0 + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 10);
        assert_eq!(
            store.can_submit_confirmation(WindowOrigin::Main, true, false, after_lock),
            Err(ConfirmationBlockReason::WrongSourceWindow)
        );
        assert_eq!(
            store.can_submit_confirmation(
                WindowOrigin::TearOff(tear_off_id),
                false,
                false,
                after_lock
            ),
            Err(ConfirmationBlockReason::FocusOutsideDialog)
        );
        // 2. Key repeat must fail.
        assert_eq!(
            store.can_submit_confirmation(
                WindowOrigin::TearOff(tear_off_id),
                true,
                true,
                after_lock
            ),
            Err(ConfirmationBlockReason::KeyRepeatIgnored)
        );
        // 3. Arm lock (< 400ms) must fail.
        assert_eq!(
            store.can_submit_confirmation(
                WindowOrigin::TearOff(tear_off_id),
                true,
                false,
                t0 + Duration::from_millis(100)
            ),
            Err(ConfirmationBlockReason::ArmLockActive)
        );
        // 4. Unopened places require explicit acknowledgment.
        assert_eq!(
            store.can_submit_confirmation(
                WindowOrigin::TearOff(tear_off_id),
                true,
                false,
                after_lock
            ),
            Err(ConfirmationBlockReason::UnopenedNotAcknowledged)
        );
        store.toggle_unopened_acknowledged();
        assert!(store
            .can_submit_confirmation(WindowOrigin::TearOff(tear_off_id), true, false, after_lock)
            .is_ok());

        // 5. Closing the tear-off via canonical toggle immediately disarms the tear-off confirmation
        //    and returns the detached tab cleanly to its originating main session.
        let closed = store.toggle_tear_off(None, WindowOrigin::TearOff(tear_off_id));
        assert!(matches!(closed, TearOffToggleOutcome::Closed { .. }));
        assert!(store.armed_confirmation.is_none());
        assert!(
            store
                .active_session()
                .expect("session")
                .open_tabs
                .iter()
                .any(|t| t.id == tab_before),
            "re-docked tab must return cleanly to the main tab strip"
        );
    }

    #[test]
    fn switching_daemon_clears_prior_sessions_and_invalidates_armed_confirmation() {
        let mut store = preview_store();
        let run = store.runs.first().expect("run").clone();
        let dec = run.decisions.first().expect("dec").clone();
        store.arm_confirmation(
            run.id,
            dec.id,
            OptionId::parse("approve").expect("opt"),
            WindowOrigin::Main,
            Instant::now(),
        );
        assert!(!store.search_palette("PAY-142").is_empty());

        let next_daemon = DaemonOption {
            id: "remote:https://team.example:8443".to_string(),
            label: "team.example".to_string(),
            is_remote: true,
            is_preview: false,
        };
        let _ = store.apply_daemon_switched(next_daemon);
        assert!(store.armed_confirmation.is_none());
        assert!(store.runs.is_empty());
        assert!(store.search_palette("PAY-142").is_empty());
    }
}
