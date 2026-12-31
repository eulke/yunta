//! Shared reactive desktop workstation store (`Entity<DesktopStore>`).
//!
//! Holds all daemon snapshots, per-session continuity state (tabs, open file,
//! scroll offsets, cursor, steer drafts, passage-keyed note drafts, opened
//! places), multi-window tear-off tracking, 2-step confirmation arming and
//! safety gates, operational states, and `Cmd+K` fuzzy continuity search.
//!
//! Both the main window and every torn-off window observe the same
//! `Entity<DesktopStore>`, keeping all views synchronized within one frame.

pub(crate) mod delivery;
mod settings;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::AnyWindowHandle;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use yunta_domain::breakdown::counted;
use yunta_domain::edit::{apply_edit, WorkflowEdit};
use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::mark::{Answerer, Mark, Marked};
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::spend::Prices;
use yunta_domain::workspaces::{Access, Workspace, WorkspaceListResult};
use yunta_protocol::methods::{
    KnowledgeSearchHit, MergeQueueStatusView, Method, PolicyStatusView, ProjectUsageView, Role,
};
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionSummaryView, DecisionView, MigrationDomain,
    MigrationPlanView, MigrationRisk, MigrationSeverity, PackSummary, PendingMigrationView,
    ProjectInitView, ProviderStatusView, RunView, SubscriptionEvent, WorkflowCheckView,
    WorkflowDiagnosticView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::model_picker::ModelLists;
use yunta_render::project_agent_profiles::ProjectAgentProfiles;
use yunta_render::provider_probe::ProviderProbe;
use yunta_render::views::{run_mark, run_word};

use crate::actions::PRIMARY_MOD_LABEL;
use crate::clock::Clock;
use crate::errors::present_protocol_inline;
pub use crate::errors::{DaemonProblem, ProblemInfo};
use crate::geometry::{
    PersistedWorkspaceGeometry, WindowGeometry, MAX_BOTTOM_DOCK_PX, MAX_LEFT_DOCK_PX,
    MIN_BOTTOM_DOCK_PX, MIN_LEFT_DOCK_PX,
};
use crate::new_run::{NewRuns, StartAccess};
use crate::plans_and_prices::PlansAndPrices;
use crate::preview::build_preview_dataset;
use crate::run_window::{run_of, RunWindows};
use crate::theme::DesktopTheme;
use crate::workspaces_model::{
    effective_project_access, InitiativePanelState, WorkInboxState, WorkspaceAdminState,
};

/// Minimum delay in milliseconds after arming a Layer 2 confirmation before `Cmd+Enter`
/// or Confirm can submit, preventing accidental double-keythrough.
pub const CONFIRMATION_ARM_LOCK_MS: u64 = 400;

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
    NewRun,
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
        Self::NewRun,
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
            Self::NewRun => "New run",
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
            Self::NewRun => "Write what the run is for, pick its workflow and start it",
            Self::Runs => "Inspect active runs, history and receipts",
            Self::Delivery => "Merge queue, work items and multi-repository initiatives",
            Self::Workspaces => {
                "Organizations, teams, workspaces, project access, operations, and rules"
            }
            Self::Health => "How work flows, its quality, the harness, and what the runs use",
            Self::Knowledge => "Federated knowledge sources, search, and learning proposals",
            Self::Settings => "Three-scope Person, Project, and Organization configuration",
            Self::Migrations => "Storage schema, projections, and configuration migrations",
            Self::Packs => "Installed workflow and prompt packs",
            Self::Providers => "The CLIs that run your agents and the models each one has",
        }
    }

    /// Single-character glyph shown on tabs.
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Inbox => "◆",
            Self::Workflows => "◇",
            Self::NewRun => "▶",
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
    Shared,
    Person,
    Project,
    Organization,
}

impl ConfigScope {
    /// The defaults come first. A project is only needed to edit an exception.
    pub const ALL: [Self; 4] = [
        Self::Shared,
        Self::Project,
        Self::Person,
        Self::Organization,
    ];

    /// The layer identifier. Shared settings have their own owner-scoped protocol.
    #[must_use]
    pub const fn api_scope(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Person => "person",
            Self::Project => "project",
            Self::Organization => "org",
        }
    }

    /// Human-readable tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Shared => "Agents & Delivery",
            Self::Person => "Personal host",
            Self::Project => "Projects",
            Self::Organization => "Policy",
        }
    }

    /// The scope a daemon calls `name`.
    pub(crate) fn named(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "shared" => Some(Self::Shared),
            "person" | "user" => Some(Self::Person),
            "project" => Some(Self::Project),
            "org" | "organization" => Some(Self::Organization),
            _ => None,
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

/// The project closest to what its organization lets each one use, in the day and in the month under
/// way. Absent while no project used any of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClosestProjects {
    pub today: Option<ProjectUsageView>,
    pub this_month: Option<ProjectUsageView>,
}

impl ClosestProjects {
    /// Takes the projects out of what `policy.status` answered, which leaves the policy alone as
    /// the source a person reads.
    fn taken_from(view: &mut ConfigSourceView) -> Self {
        let Ok(mut status) = serde_json::from_str::<PolicyStatusView>(&view.source) else {
            return Self::default();
        };
        let closest = Self {
            today: status.today.take(),
            this_month: status.this_month.take(),
        };
        if let Ok(source) = serde_json::to_string_pretty(&status) {
            view.source = source;
        }
        closest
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
    /// What the limits of an organization are measured against. Empty for any other layer.
    pub(crate) closest: ClosestProjects,
    pub(crate) saving: bool,
    pub(crate) fields: Result<yunta_domain::settings::ConfigForm, String>,
    pub(crate) preview_error: Option<String>,
    /// Every project covered by the shared revision, including those outside navigation.
    pub(crate) affected_projects: Vec<String>,
}

impl ConfigScope {
    pub(crate) fn form(
        self,
        source: &str,
        edits: &[yunta_domain::settings::ConfigEdit],
    ) -> Result<yunta_domain::settings::ConfigForm, String> {
        use yunta_domain::config::ConfigScope as Scope;
        let layer = match self {
            Self::Shared => Scope::Shared,
            Self::Project => Scope::Project,
            Self::Person => Scope::Person,
            Self::Organization => {
                let values: serde_json::Value = serde_json::from_str(source)
                    .map_err(|_| "Enter valid JSON for organization policy data.".to_string())?;
                return Ok(yunta_domain::settings::ConfigForm {
                    source: source.into(),
                    fields: limits_of_policy(&values),
                    values,
                    catalog: None,
                });
            }
        };
        yunta_domain::settings::form(source, layer, edits, None)
    }
}

/// The key of the policy in what `policy.status` answers.
const POLICY: &str = "policy";
/// The key that says there that the daemon left the limits in dollars out.
const PRICES_HIDDEN: &str = "prices_hidden";

/// The limits of the policy in `status`, each at its place there.
fn limits_of_policy(status: &serde_json::Value) -> Vec<yunta_domain::settings::ConfigField> {
    let policy = status.get(POLICY).cloned().unwrap_or_default();
    let policy = serde_json::from_value::<yunta_domain::policy::OrgPolicy>(policy);
    let is_hidden = status.get(PRICES_HIDDEN).and_then(|it| it.as_bool()) == Some(true);
    let prices = if is_hidden {
        Prices::Hidden
    } else {
        Prices::Shown
    };
    let fields = policy.map(|policy| yunta_domain::settings::policy_fields(&policy, prices));
    let mut fields = fields.unwrap_or_default();
    for field in &mut fields {
        field.path.insert(0, POLICY.to_string());
    }
    fields
}

impl ConfigScopeEditorState {
    /// Creates an editor state from a loaded [`ConfigSourceView`].
    #[must_use]
    pub fn from_source_view(scope: ConfigScope, mut view: ConfigSourceView) -> Self {
        let closest = match scope {
            ConfigScope::Organization => ClosestProjects::taken_from(&mut view),
            ConfigScope::Shared | ConfigScope::Person | ConfigScope::Project => {
                ClosestProjects::default()
            }
        };
        Self {
            scope,
            closest,
            saving: false,
            fields: scope.form(&view.source, &[]),
            preview_error: None,
            affected_projects: Vec::new(),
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
                "Choose registered projects. Configure members, teams, operations, and rules directly in Workspaces."
            }
        }
    }
}

/// Product workspace selection shared by the sessions dock and the New run screen.
#[derive(Debug, Clone, Default)]
pub struct WorkspacePicker {
    pub items: Vec<Workspace>,
    /// The workflows of the selected project, once the daemon listed them.
    pub workflows: Option<Vec<WorkflowSummaryView>>,
    pub can_manage: bool,
    /// Server-reported `workspace.enabled` state when available (`None` if unavailable).
    pub access_checks_enabled: Option<bool>,
    pub selected: Option<String>,
    pub project: Option<String>,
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
}

/// Live transport health shown in the status bar and titlebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Preview,
    Disconnected(DaemonProblem),
}

/// Workstation operational mode across all supported states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationalState {
    Normal,
    Empty,
    Loading,
    Error(DaemonProblem),
    ReadOnly(String),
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
            Self::Error(problem) => Some(problem.badge_label()),
            Self::ReadOnly(_) => Some("Read-only"),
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
    Terminal,
}

/// Which window of the app shows something, or a person acts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowOrigin {
    Main,
    TearOff(u64),
}

/// Content kind opened inside a center editor tab or torn-off window.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabKind {
    /// The window of a run.
    Run {
        run_id: RunId,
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

/// Characters of a run's name in its tab: what a tab shows of it beside the
/// run's short id.
const TAB_TITLE: usize = 38;

/// `text` in at most `longest` characters: cut after a whole word, and an
/// ellipsis says that more follows.
fn cut_at_a_word(text: &str, longest: usize) -> String {
    if text.chars().count() <= longest {
        return text.to_string();
    }
    let kept: String = text.chars().take(longest).collect();
    let whole = kept.rfind(' ').and_then(|at| kept.get(..at));
    format!("{}…", whole.unwrap_or(&kept).trim_end())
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
    #[must_use]
    pub fn run(run: &RunView) -> Self {
        let short = run.id.short_id();
        let called = run
            .target
            .as_ref()
            .and_then(|t| t.work_item.as_deref())
            .or(run.request.as_deref())
            .unwrap_or(&run.workflow);
        Self {
            id: format!("run:{}", run.id),
            title: format!("{} · r/{short}", cut_at_a_word(called, TAB_TITLE)),
            kind: TabKind::Run {
                run_id: run.id.clone(),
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
            TabKind::Run { .. } => "●",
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
    /// The torn-off window closed and its tab is back in the main one.
    Closed {
        tear_off_id: u64,
        window_handle: Option<AnyWindowHandle>,
    },
    /// No active tab was available to tear off.
    NothingToTearOff,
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
    FocusOutsideDialog,
    WrongSourceWindow,
    KeyRepeatIgnored,
    ArmLockActive,
    DaemonSwitched,
    AlreadySubmitting,
}

impl ConfirmationBlockReason {
    /// What the sheet says when it is blocked.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NotArmed => "Nothing is waiting to be confirmed.",
            Self::ReadOnlyAccess => "Applying migrations needs an administrator.",
            Self::FocusOutsideDialog => {
                "Click inside the confirmation dialog before pressing Cmd/Ctrl+Enter."
            }
            Self::WrongSourceWindow => "Confirm from the window where this was armed.",
            Self::KeyRepeatIgnored => "Release and press Cmd/Ctrl+Enter once to confirm.",
            Self::ArmLockActive => "Safety lock active (400ms) after arming.",
            Self::DaemonSwitched => "Active daemon switched; re-arm against the current daemon.",
            Self::AlreadySubmitting => "Submission already in progress.",
        }
    }
}

/// Subtle transient banner shown inside the status strip without stealing focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusNotice {
    pub message: String,
    pub is_error: bool,
}

impl StatusNotice {
    /// Constructs a plain-English error notice from a [`yunta_protocol::error::ProtocolError`].
    #[must_use]
    pub fn of_protocol_error(err: &yunta_protocol::error::ProtocolError) -> Self {
        Self {
            message: present_protocol_inline(err),
            is_error: true,
        }
    }

    /// Constructs an error notice from a [`DaemonProblem`].
    #[must_use]
    pub fn of_problem(problem: &DaemonProblem) -> Self {
        Self {
            message: problem.inline_text(),
            is_error: true,
        }
    }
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
    /// The run of the preview in one state its window can be in.
    OpenExample(RunId),
    RunCommand(PaletteCommand),
}

/// Built-in workstation commands available inside `Cmd+K`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    ToggleLeftDock,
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
    SetStatePolicyOff,
}

/// One ranked match returned by [`DesktopStore::search_palette`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub id: String,
    pub group: PaletteGroup,
    pub title: String,
    pub subtitle: String,
    /// How the run or the decision stands. Nothing else has a state.
    pub mark: Option<Mark>,
    pub accessory: String,
    pub match_indices: Vec<u32>,
    pub preview_title: String,
    pub preview_lines: Vec<String>,
    pub target: PaletteTarget,
}

/// Shared workstation state entity observed by main and tear-off windows.
pub struct DesktopStore {
    pub theme: DesktopTheme,
    pub clock: Clock,
    pub last_appearance: gpui::WindowAppearance,
    pub geometry_path: Option<PathBuf>,
    pub main_window_geometry: WindowGeometry,
    pub tearoff_window_geometry: WindowGeometry,
    pub last_project_root: Option<String>,
    pub needs_project_picker: bool,
    pub pending_terminal_launch: Option<TerminalLaunchRequest>,

    pub active_daemon: DaemonOption,
    pub available_daemons: Vec<DaemonOption>,
    pub connection_state: ConnectionState,
    pub latency_ms: Option<u64>,
    pub daemon_status: Option<DaemonStatusView>,
    pub connected_role: Option<Role>,
    pub maintenance_reason: Option<String>,
    pub migration_plan: Option<MigrationPlanView>,
    pub migration_plan_error: Option<String>,
    pub(crate) new_runs: NewRuns,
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
    pub receipt_details: Option<RunId>,
    pub workflows: Vec<WorkflowSummaryView>,
    pub open_decisions: BTreeMap<RunId, Vec<DecisionSummaryView>>,
    pub loaded_decisions: BTreeMap<DecisionId, DecisionView>,
    pub file_trees: BTreeMap<String, Vec<WorktreeFileEntry>>,
    pub cached_file_contents: BTreeMap<String, String>,

    pub sessions: BTreeMap<String, SessionContinuity>,
    pub session_tabs: Vec<String>,
    pub active_session_id: String,

    pub left_dock_open: bool,
    pub left_dock_px: f32,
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
    pub armed_migration_confirmation: Option<ArmedMigrationConfirmation>,

    pub(crate) run_windows: RunWindows,
    /// How a diff shows in every window of a run.
    pub diff_mode: DiffViewMode,
    pub stale_decisions: BTreeSet<DecisionId>,
    pub decision_invalidation_seq: BTreeMap<DecisionId, u64>,
    pub run_mutation_seq: u64,
    /// The runs the daemon deleted since the app reached it: nothing it still says of one brings
    /// it back.
    deleted_runs: BTreeSet<RunId>,
    /// When a run left, as `run_mutation_seq` counts: a list asked for before shows it no more.
    departed_run_seqs: BTreeMap<RunId, u64>,
    created_run_seqs: BTreeMap<RunId, u64>,
    pub health_policy_off: Option<String>,
    pub workflow_editors: BTreeMap<String, WorkflowEditorState>,
    /// Recent names only affect ordering inside this daemon's current catalog.
    pub(crate) recent_workflows: Vec<String>,
    pub config_editors: BTreeMap<ConfigScope, ConfigScopeEditorState>,
    pub(crate) owners: settings::Owners,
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
    /// The models the Providers page shows, and which question about them is on its way.
    pub provider_models: ModelLists,
    pub(crate) plans_and_prices: PlansAndPrices,
    /// The agent profiles of the project the app is on, as its configuration resolves. `None` until the
    /// daemon says them.
    pub(crate) project_agent_profiles: Option<ProjectAgentProfiles>,
    /// Where Settings opens, the next time it paints.
    pub(crate) settings_at: Option<SettingsAt>,
    /// The last probe asked for each provider, painted on its card in the Providers view.
    pub provider_probes: BTreeMap<String, ProviderProbe>,
    pub work_subtab: WorkSubtab,
    pub work_status_filter: Option<RunStatus>,
}

/// A part of Settings that something outside it leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettingsAt {
    AgentProfiles,
    /// The list of who takes over from this agent profile, open.
    FallbacksOf(String),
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
            clock: Clock::default(),
            last_appearance: gpui::WindowAppearance::Dark,
            geometry_path,
            main_window_geometry: geom.main_window,
            tearoff_window_geometry: geom.tearoff_window,
            last_project_root: geom.last_project_root.clone(),
            needs_project_picker: false,
            pending_terminal_launch: None,
            active_daemon,
            available_daemons,
            connection_state: if is_preview {
                ConnectionState::Preview
            } else if is_unconfigured {
                ConnectionState::Disconnected(DaemonProblem::offline(
                    "No remote server configured.",
                ))
            } else {
                ConnectionState::Connecting
            },
            latency_ms: if is_preview { Some(1) } else { None },
            daemon_status: None,
            connected_role: None,
            maintenance_reason: None,
            migration_plan: None,
            migration_plan_error: None,
            new_runs: NewRuns::default(),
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
            receipt_details: None,
            workflows: Vec::new(),
            open_decisions: BTreeMap::new(),
            loaded_decisions: BTreeMap::new(),
            file_trees: BTreeMap::new(),
            cached_file_contents: BTreeMap::new(),
            sessions: BTreeMap::new(),
            session_tabs: Vec::new(),
            active_session_id: OVERVIEW_SESSION_ID.to_string(),
            left_dock_open: geom.left_dock_open,
            left_dock_px: geom.left_dock_px,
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
            armed_migration_confirmation: None,
            run_windows: RunWindows::default(),
            diff_mode: DiffViewMode::Unified,
            stale_decisions: BTreeSet::new(),
            decision_invalidation_seq: BTreeMap::new(),
            run_mutation_seq: 0,
            deleted_runs: BTreeSet::new(),
            departed_run_seqs: BTreeMap::new(),
            created_run_seqs: BTreeMap::new(),
            health_policy_off: None,
            workflow_editors: BTreeMap::new(),
            recent_workflows: Vec::new(),
            config_editors: BTreeMap::new(),
            owners: settings::Owners::default(),
            config_project: None,
            project_drafts: BTreeMap::new(),
            config_scope_seq: BTreeMap::new(),
            active_settings_scope: ConfigScope::Shared,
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
            provider_models: ModelLists::default(),
            plans_and_prices: PlansAndPrices::default(),
            project_agent_profiles: None,
            settings_at: None,
            provider_probes: BTreeMap::new(),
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
            bridges: data.bridges,
            account_links: Some(data.account_links),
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
        self.config_project = Some(crate::preview::new_run::PROJECT.to_owned());
        self.preview_settings_owners();
        for (scope, editor) in &mut self.config_editors {
            if let Ok(form) = &mut editor.fields {
                crate::preview::leeway::under_the_organization(*scope, form);
            }
        }
        for scope in ConfigScope::ALL {
            self.bump_config_scope_seq(scope);
        }
        self.metrics_summary = Some(data.metrics_summary);
        self.knowledge_sources = data.knowledge_sources;
        self.learning_proposals = data.learning_proposals;
        self.merge_queue = Some(data.merge_queue);
        self.initiatives = data.initiatives;
        self.packs = data.packs;
        self.providers = data.providers;
        self.connected_role = Some(Role::Admin);
        self.maintenance_reason = None;
        self.migration_plan = Some(data.migration_plan);
        self.migration_plan_error = None;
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

    /// Identity of a draft in this daemon. Shared drafts follow the owner even without a project.
    pub(crate) fn config_target(&self, scope: ConfigScope) -> Option<String> {
        match scope {
            ConfigScope::Shared => self.owners.key(),
            ConfigScope::Project => self.config_project.clone(),
            ConfigScope::Person | ConfigScope::Organization => None,
        }
    }

    /// The project for an exception. A shared layer can apply to several projects.
    pub(crate) fn settings_project(&self) -> Option<String> {
        (self.active_settings_scope == ConfigScope::Project).then(|| {
            self.config_project_name()
                .unwrap_or("this project")
                .to_owned()
        })
    }

    pub(crate) fn sync_config_project(&mut self) {
        let project = self.new_run_place().project;
        self.set_config_project(project);
    }

    pub(crate) fn set_config_project(&mut self, project: Option<String>) {
        if project == self.config_project || self.active_daemon.is_preview {
            return;
        }
        self.owners.delivery.close();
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

    /// A completed save belongs to its own project or owner after a switch.
    pub(crate) fn saving_editor(
        &mut self,
        scope: ConfigScope,
        project: &Option<String>,
    ) -> Option<&mut ConfigScopeEditorState> {
        if scope == ConfigScope::Project && &self.config_project != project {
            self.project_drafts.get_mut(project)
        } else if scope == ConfigScope::Shared && &self.owners.key() != project {
            self.owners.drafts.get_mut(project.as_ref()?)
        } else {
            self.config_editors.get_mut(&scope)
        }
    }

    /// Applies an interactive draft edit to `scope`, advancing its per-scope sequence so
    /// any in-flight `config.get` refresh cannot overwrite edits started after dispatch.
    pub fn edit_config_draft(&mut self, scope: ConfigScope, text: String) -> bool {
        let updated = if let Some(ed) = self.config_editors.get_mut(&scope) {
            if !ed.read_only {
                let was = std::mem::replace(&mut ed.fields, scope.form(&text, &[]));
                if let (Ok(was), Ok(now)) = (&was, &mut ed.fields) {
                    now.keep_the_other_layers(was);
                }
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

    /// Shared defaults follow the owner's grants. Host and project files require daemon administration.
    #[must_use]
    pub fn can_edit_config(&self, scope: ConfigScope) -> bool {
        if scope == ConfigScope::Shared {
            return self.maintenance_reason.is_none()
                && self.owners.error.is_none()
                && self.owners.managed().is_some()
                && self
                    .connected_role
                    .is_some_and(|role| role.can_invoke(Method::SettingsSave));
        }
        scope != ConfigScope::Organization
            && (scope != ConfigScope::Project
                || self.active_daemon.is_preview
                || self.config_project_available())
            && !(scope == ConfigScope::Person && self.active_daemon.is_remote)
            && self.maintenance_reason.is_none()
            && self.is_admin()
    }

    pub(crate) fn config_project_available(&self) -> bool {
        if let Some(group) = self.owners.current() {
            return self
                .config_project_name()
                .is_some_and(|name| group.projects.iter().any(|project| project == name));
        }
        if self.owners.loaded {
            return false;
        }
        self.config_is_launch_project()
    }

    pub(crate) fn config_project_name(&self) -> Option<&str> {
        self.config_project
            .as_deref()
            .or_else(|| self.launch_folder())
    }

    pub(crate) fn config_is_launch_project(&self) -> bool {
        let place = self.new_run_place();
        (place.project == self.config_project
            || place.project.as_deref().or_else(|| self.launch_folder())
                == self.config_project.as_deref())
            && (place.workspace.is_none() || place.project.is_some())
            && (place.follows.is_none() || self.corrected_source().is_some())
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
            ConfigScope::Shared | ConfigScope::Person | ConfigScope::Organization => {
                return Vec::new()
            }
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

    /// Exports current layout and bounds for atomic persistence.
    #[must_use]
    pub fn snapshot_geometry(&self) -> PersistedWorkspaceGeometry {
        PersistedWorkspaceGeometry {
            main_window: self.main_window_geometry,
            tearoff_window: self.tearoff_window_geometry,
            left_dock_open: self.left_dock_open,
            left_dock_px: self.left_dock_px,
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
                session.open_or_focus_tab(EditorTab::run(run));
            }
            self.sessions.insert(session_id.to_string(), session);
        }
        if !self.session_tabs.iter().any(|s| s == session_id) {
            self.session_tabs.push(session_id.to_string());
        }
        if self.active_session_id != session_id {
            self.receipt_details = None;
        }
        self.active_session_id = session_id.to_string();
        self.context_menu_run = None;
        self.persist_geometry();
    }

    /// A run link restores the editor unless a global view covers it.
    pub(crate) fn show_run(&mut self, session_id: &str) {
        self.switch_session(session_id);
        let covered = |tab: &EditorTab| {
            matches!(
                tab.kind,
                TabKind::FactoryView { .. } | TabKind::Workflow { .. }
            )
        };
        let session = self.active_session();
        if session.and_then(|s| s.active_tab()).is_none_or(covered) {
            if let Some(tab) = self.active_run().map(EditorTab::run) {
                self.active_session_mut().open_or_focus_tab(tab);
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
                inputs: Vec::new(),
                has_agents: false,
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

    /// Toggles splitting the active tab into the right-hand split pane (`Cmd+\`).
    pub fn toggle_split_right(&mut self) {
        let session = self.active_session_mut();
        if session.split_right_tab.is_some() {
            session.split_right_tab = None;
        } else if let Some(tab) = session.active_tab().cloned() {
            session.split_right_tab = Some(tab);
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
    /// may predate the ask. Not a stale mark: the view on display is not known to be old.
    pub fn owe_decision_read(&mut self, decision_id: &DecisionId) {
        let seq = self
            .decision_invalidation_seq
            .entry(decision_id.clone())
            .or_insert(0);
        *seq = seq.saturating_add(1);
    }

    pub(crate) fn mark_decision_stale(&mut self, decision_id: DecisionId) {
        self.owe_decision_read(&decision_id);
        self.stale_decisions.insert(decision_id);
    }

    /// Applies a full `run.list` snapshot while preserving surviving sessions' continuity state,
    /// reconciling departed runs (cleaning sessions, decisions and torn-off windows), and marking
    /// changed reviews stale.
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

        // Filter out runs that left after this refresh began and keep newer local revisions.
        let mut normalized_runs: Vec<RunView> = Vec::with_capacity(runs.len());
        let mut seen_incoming: BTreeSet<RunId> = BTreeSet::new();
        for incoming in runs {
            let left = self.departed_run_seqs.get(&incoming.id);
            if self.deleted_runs.contains(&incoming.id)
                || left.is_some_and(|&seq| seq > base_mutation_seq)
            {
                continue;
            }
            if !seen_incoming.insert(incoming.id.clone()) {
                continue;
            }
            if let Some(prev) = existing_by_id.get(&incoming.id) {
                if prev.progress() > incoming.progress() {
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
            for dec in self.loaded_decisions.values() {
                if !merged_run_ids.contains(&dec.run) {
                    departed.insert(dec.run.clone());
                }
            }
            for rid in departed {
                closed_handles.extend(self.forget_run(&rid));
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
        let torn_off = self.runs_torn_off();
        let mut stale_ids: Vec<DecisionId> = Vec::new();
        for run in &self.runs {
            let open: Vec<DecisionSummaryView> = run
                .decisions
                .iter()
                .filter(|d| d.asks_person())
                .cloned()
                .collect();
            let prev_open = prev_open_map.get(&run.id).cloned().unwrap_or_default();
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
            let key = run.id.as_str().to_string();
            let entry = self
                .sessions
                .entry(key.clone())
                .or_insert_with(|| SessionContinuity::new(key.clone()));
            if let Some(tree) = run.trees.first() {
                entry.worktree_path = Some(PathBuf::from(&tree.path));
            }
            if entry.open_tabs.is_empty() && !torn_off.contains(&run.id) {
                entry.open_or_focus_tab(EditorTab::run(run));
            }
            if !self.session_tabs.iter().any(|s| s == &key) {
                self.session_tabs.push(key);
            }
        }
        for id in stale_ids {
            self.mark_decision_stale(id);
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
            let left = self.active_session_id.clone();
            if self.keep_pages_from(&left) {
                // The person stays on the page they are on.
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
        // Reject stale out-of-order updates before mutating any derived state.
        let is_stale = |held: &RunView| held.id == run.id && run.progress() < held.progress();
        if self.deleted_runs.contains(&run.id) || self.runs.iter().any(is_stale) {
            return;
        }

        let prev_open = self
            .open_decisions
            .get(&run.id)
            .cloned()
            .unwrap_or_default();
        let open: Vec<DecisionSummaryView> = run
            .decisions
            .iter()
            .filter(|d| d.asks_person())
            .cloned()
            .collect();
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

        let key = run.id.as_str().to_string();
        if let Some(existing) = self.runs.iter_mut().find(|r| r.id == run.id) {
            *existing = run.clone();
        } else {
            self.run_mutation_seq = self.run_mutation_seq.saturating_add(1);
            self.departed_run_seqs.remove(&run.id);
            self.created_run_seqs
                .insert(run.id.clone(), self.run_mutation_seq);
            self.runs.insert(0, run.clone());
        }
        // One in a window of its own does not come back to this one by itself.
        let torn_off = self.runs_torn_off().contains(&run.id);
        let session = self
            .sessions
            .entry(key.clone())
            .or_insert_with(|| SessionContinuity::new(key.clone()));
        if let Some(tree) = run.trees.first() {
            session.worktree_path = Some(PathBuf::from(&tree.path));
        }
        if session.open_tabs.is_empty() && !torn_off {
            session.open_or_focus_tab(EditorTab::run(&run));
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

    /// Takes the run a person waits for, or tells them that it was deleted since. Whether it is
    /// there to show.
    pub(crate) fn take_awaited_run(&mut self, run: RunView) -> bool {
        let id = run.id.clone();
        self.apply_run_update(run);
        let is_there = self.runs.iter().any(|held| held.id == id);
        if !is_there {
            self.status_notice = Some(StatusNotice {
                message: format!("Deleted run {}.", id.short_id()),
                is_error: false,
            });
        }
        is_there
    }

    /// Applies a loaded full [`DecisionView`], which the Inbox shows before a person opens its run.
    pub fn apply_decision_loaded(&mut self, decision: DecisionView) {
        self.stale_decisions.remove(&decision.id);
        self.loaded_decisions.insert(decision.id.clone(), decision);
    }

    /// Moves the pages of the app a person has on screen out of the tabs of `session`, whose run
    /// is gone: they open among the tabs of a run and show nothing of it. Whether one was there.
    fn keep_pages_from(&mut self, session: &str) -> bool {
        let is_page = |tab: &&EditorTab| matches!(tab.kind, TabKind::FactoryView { .. });
        for torn in self.torn_off_tabs.values_mut() {
            if torn.session_id == session && is_page(&&torn.tab) {
                torn.session_id = OVERVIEW_SESSION_ID.to_string();
            }
        }
        let shown = (self.sessions.get(session))
            .filter(|_| self.active_session_id == session)
            .and_then(|open| {
                let shown = open.active_tab().into_iter().chain(&open.split_right_tab);
                shown.into_iter().find(is_page).cloned()
            });
        let Some(page) = shown else {
            return false;
        };
        self.active_session_id = OVERVIEW_SESSION_ID.to_string();
        self.active_session_mut().open_or_focus_tab(page);
        true
    }

    /// The daemon deleted a run: it leaves for good. Returns what [`Self::forget_run`] does.
    pub fn apply_run_deleted(&mut self, run_id: &RunId) -> Vec<AnyWindowHandle> {
        self.deleted_runs.insert(run_id.clone());
        self.forget_run(run_id)
    }

    /// The daemon went away and is back. Its store may be an older one, restored, so what it says
    /// counts again, also of a run that was deleted.
    pub(crate) fn forget_deletions(&mut self) {
        self.deleted_runs.clear();
    }

    /// Removes a run from all local caches, session tabs, and tear-offs, returning any GPUI
    /// tear-off window handles that belonged to it so the caller can close those native windows
    /// cleanly. Not a deletion: a run that is out of sight comes back when the daemon shows it.
    fn forget_run(&mut self, run_id: &RunId) -> Vec<AnyWindowHandle> {
        let id_str = run_id.as_str().to_string();
        self.inbox.forget_run(run_id);
        self.run_mutation_seq = self.run_mutation_seq.saturating_add(1);
        self.created_run_seqs.remove(run_id);
        self.departed_run_seqs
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
        self.forget_run_window(run_id);
        self.file_trees.remove(&id_str);
        self.keep_pages_from(&id_str);
        self.sessions.remove(&id_str);
        self.session_tabs.retain(|sid| sid != &id_str);

        let torn_ids: Vec<u64> = self
            .torn_off_tabs
            .iter()
            .filter_map(|(&tid, entry)| {
                let matches_run = entry.session_id == id_str || run_of(&entry.tab) == Some(run_id);
                matches_run.then_some(tid)
            })
            .collect();
        let mut closed_handles = Vec::new();
        for tid in torn_ids {
            if let Some(removed) = self.torn_off_tabs.remove(&tid) {
                let origin = WindowOrigin::TearOff(tid);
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
                    decisions.into_iter().filter(|d| d.asks_person()).collect();
                if open.is_empty() {
                    self.open_decisions.remove(&run_id);
                } else {
                    self.open_decisions.insert(run_id.clone(), open);
                }
            }
            SubscriptionEvent::RunDeleted { run_id, .. } => {
                // Tear-off handles are closed by the subscription pump caller when present.
                let _closed = self.apply_run_deleted(&run_id);
            }
            // What an agent says goes to the window that shows its run, with the calls it brings.
            SubscriptionEvent::RunVoice { .. }
            | SubscriptionEvent::MergeQueueChanged { .. }
            | SubscriptionEvent::InitiativesChanged { .. }
            | SubscriptionEvent::ResyncRequired { .. } => {}
        }
    }

    /// Resets daemon-scoped runs, sessions, decisions, and tear-offs cleanly upon switching
    /// daemons so prior daemon sessions never leak into `Cmd+K`.
    pub fn apply_daemon_switched(&mut self, daemon: DaemonOption) -> Vec<AnyWindowHandle> {
        let closed_handles: Vec<AnyWindowHandle> = self
            .torn_off_tabs
            .values()
            .filter_map(|t| t.window_handle)
            .collect();
        self.torn_off_tabs.clear();
        self.armed_migration_confirmation = None;
        self.leave_new_runs();
        self.leave_run_windows();
        self.active_daemon = daemon.clone();
        self.inbox = Default::default();
        self.receipt_details = None;
        self.latency_ms = None;
        self.daemon_status = None;
        self.connected_role = None;
        self.maintenance_reason = None;
        self.migration_plan = None;
        self.migration_plan_error = None;
        self.init_preview = None;
        self.init_preview_loading = false;
        self.init_submitting = false;
        self.init_show_yaml = false;
        self.migration_applying = false;
        self.status_notice = None;
        self.pending_terminal_launch = None;
        self.close_palette();
        self.palette_query.clear();
        self.palette_selected_index = 0;
        self.daemon_popover_open = false;
        self.context_menu_run = None;
        self.runs.clear();
        self.workflows.clear();
        self.projects.clear();
        self.workspace_picker = WorkspacePicker::default();
        self.workspace_admin = WorkspaceAdminState::default();
        self.work_inbox = WorkInboxState::default();
        self.open_decisions.clear();
        self.loaded_decisions.clear();
        self.file_trees.clear();
        self.cached_file_contents.clear();
        self.workflow_editors.clear();
        self.recent_workflows.clear();
        self.config_editors.clear();
        self.owners = settings::Owners::default();
        self.active_settings_scope = ConfigScope::Shared;
        self.config_project = None;
        self.project_drafts.clear();
        self.config_scope_seq.clear();
        self.stale_decisions.clear();
        self.decision_invalidation_seq.clear();
        self.run_mutation_seq = 0;
        self.deleted_runs.clear();
        self.departed_run_seqs.clear();
        self.created_run_seqs.clear();
        self.health_policy_off = None;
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
        self.provider_models = ModelLists::default();
        self.plans_and_prices = PlansAndPrices::default();
        self.project_agent_profiles = None;
        self.provider_probes.clear();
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
            self.connection_state = ConnectionState::Disconnected(DaemonProblem::offline(
                "No remote server configured.",
            ));
            self.operational_state = OperationalState::Normal;
        } else {
            self.open_inbox();
            self.connection_state = ConnectionState::Connecting;
            self.operational_state = OperationalState::Loading;
        }
        closed_handles
    }

    /// Puts the New run screen, and what follows its project, on another project.
    pub fn select_workspace(&mut self, id: Option<String>, project: Option<String>) -> bool {
        if self.init_submitting {
            return false;
        }
        let project = match &id {
            None => match project {
                Some(name) if self.standalone_projects().any(|item| item.name == name) => {
                    Some(name)
                }
                Some(_) => return false,
                None => None,
            },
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
        self.workspace_picker.workflows = None;
        self.leave_correction();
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
        if self.start_access() != StartAccess::Granted {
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
    /// Returns the tab to its originating session pane at its prior slot, and lets go of the
    /// palette and of the migration that window was confirming.
    pub fn close_tear_off(&mut self, tear_off_id: u64) -> Option<TornOffTab> {
        let removed = self.torn_off_tabs.remove(&tear_off_id)?;
        let origin = WindowOrigin::TearOff(tear_off_id);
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

    /// Adjusts left dock width within clamped bounds.
    pub fn resize_left_dock(&mut self, width: f32) {
        self.left_dock_px = width.clamp(MIN_LEFT_DOCK_PX, MAX_LEFT_DOCK_PX);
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

    /// Opens the run of the preview that is `run`, which joins the lists from then on.
    pub(crate) fn open_example(&mut self, run: &RunId) {
        let mut examples = crate::preview::run_window::runs().iter();
        let Some(example) = examples.find(|example| example.run.id == *run) else {
            return;
        };
        self.apply_run_update(example.run.clone());
        if let Some(decision) = &example.decision {
            self.apply_decision_loaded(decision.clone());
        }
        self.open_run_at(run, None, None);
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
            let state_text = run_word(run);
            let mut preview_lines = Vec::new();
            preview_lines.push(format!("Workflow: {} | State: {state_text}", run.workflow));
            if let Some(ref br) = run.branch {
                preview_lines.push(format!("Branch: {br}"));
            }
            let known = self.run_screen(&run.id);
            if let Some(thread) = known.and_then(|screen| screen.window.thread()) {
                preview_lines.push(thread.moment.clone());
                preview_lines.push(thread.outlook.text.clone());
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
                mark: Some(run_mark(run)),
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
                    preview_lines.push(plan.claim.clone());
                    preview_lines.push(format!("Steps: {}", plan.steps.len()));
                }
                preview_lines.push(format!("Notes: {}", d.notes.len()));
            }
            candidates.push(PaletteItem {
                id: format!("decision:{}", dec.id),
                group: PaletteGroup::Decisions,
                title: question,
                subtitle: format!("r/{} - {}", run_id.short_id(), dec.node),
                mark: Some(dec.kind.mark()),
                accessory: Answerer::of(dec.can_resolve).word_of(&dec.kind).to_string(),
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
            if section == FactorySection::NewRun && !self.can_open_new_run() {
                continue;
            }
            let shortcut = match section {
                FactorySection::Inbox => format!("{PRIMARY_MOD_LABEL}+I"),
                FactorySection::Settings => format!("{PRIMARY_MOD_LABEL}+,"),
                FactorySection::NewRun => format!("{PRIMARY_MOD_LABEL}+N"),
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
                    let items = counted(plan.items.len(), "item", "items");
                    preview_lines.push(format!("Pending migrations: {items}"));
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
                mark: None,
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
                    mark: None,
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
                mark: None,
                accessory: counted(wf.node_count, "node", "nodes"),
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
                    "State: Policy Off",
                    "Preview organization policy-disabled notice",
                    "preview".to_string(),
                    PaletteCommand::SetStatePolicyOff,
                ),
            ]);
            for example in crate::preview::run_window::runs() {
                let title = format!("State: {}", example.words());
                candidates.push(PaletteItem {
                    id: format!("example:{}", example.state),
                    group: PaletteGroup::Commands,
                    title: title.clone(),
                    subtitle: "Open a run in this state".to_string(),
                    mark: None,
                    accessory: "preview".to_string(),
                    match_indices: Vec::new(),
                    preview_title: title,
                    preview_lines: vec![
                        example.thread.moment.clone(),
                        example.thread.outlook.text.clone(),
                    ],
                    target: PaletteTarget::OpenExample(example.run.id.clone()),
                });
            }
        }

        for (title, subtitle, shortcut, cmd) in commands {
            candidates.push(PaletteItem {
                id: format!("cmd:{title}"),
                group: PaletteGroup::Commands,
                title: title.to_string(),
                subtitle: subtitle.to_string(),
                mark: None,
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

/// Returns the trailing 6 characters of a [`DecisionId`] for compact UI labels.
#[must_use]
pub fn short_decision_id(id: &DecisionId) -> &str {
    let s = id.as_str();
    let skip = s.len().saturating_sub(6);
    s.get(skip..).unwrap_or(s)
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
    fn a_file_stays_as_the_person_left_it_while_they_go_to_another_run_and_the_first_moves() {
        let mut store = preview_store();
        let first_id = store.runs.first().expect("run 1").id.as_str().to_string();
        let second_id = store.runs.get(1).expect("run 2").id.as_str().to_string();

        store.switch_session(&first_id);
        store.open_file_tab("src/retry.rs".to_string(), Some(42));
        store.set_scroll_and_cursor(240, 42, 12);

        store.switch_session(&second_id);
        assert_ne!(store.active_session_id, first_id);

        let mut updated = store.runs.first().expect("run 1").clone();
        updated.revision += 1;
        store.apply_run_update(updated);

        store.switch_session(&first_id);
        let restored = store.active_session().expect("restored session");
        assert_eq!(restored.open_file.as_deref(), Some("src/retry.rs"));
        assert_eq!(restored.scroll_offset, 240);
        assert_eq!(restored.cursor_line, 42);
        assert_eq!(restored.cursor_col, 12);
    }

    /// The forge says a pull request was merged once its run is over, so the run keeps its
    /// revision, and an answer read before the merge can arrive after it.
    #[test]
    fn a_merged_pull_request_stays_merged_whichever_comes_last() {
        let pull_request = |state: &str| yunta_protocol::views::PullRequestView {
            number: 7,
            url: "https://github.com/acme/build/pull/7".to_string(),
            head_branch: "yunta/retry-backoff".to_string(),
            base_branch: "main".to_string(),
            state: state.to_string(),
            merge_commit: None,
            stale: false,
        };
        let mut store = preview_store();
        let mut open = store.runs.first().expect("run").clone();
        open.pull_request = Some(pull_request("open"));
        let mut merged = open.clone();
        merged.pull_request = Some(pull_request("merged"));
        let says = |store: &DesktopStore| {
            let run = store.runs.iter().find(|run| run.id == open.id);
            let pull_request = run.and_then(|run| run.pull_request.clone());
            pull_request.map(|pull_request| pull_request.state)
        };

        store.apply_run_update(open.clone());
        assert_eq!(says(&store).as_deref(), Some("open"));
        store.apply_run_update(merged);
        store.apply_run_update(open.clone());
        assert_eq!(says(&store).as_deref(), Some("merged"), "one run read");
        store.apply_runs_snapshot(vec![open.clone()]);
        assert_eq!(says(&store).as_deref(), Some("merged"), "a list read");
    }

    /// What was read before a run was deleted can arrive after the daemon says that it was.
    #[test]
    fn a_deleted_run_stays_deleted_and_one_out_of_sight_comes_back() {
        let mut store = preview_store();
        let run = store.runs.first().expect("run").clone();
        let is_there = |store: &DesktopStore| {
            let has_tab = store.session_tabs.iter().any(|tab| tab == run.id.as_str());
            let is_listed = store.runs.iter().any(|held| held.id == run.id);
            assert_eq!(has_tab, is_listed);
            is_listed
        };

        store.apply_runs_snapshot(Vec::new());
        assert!(!is_there(&store));
        assert!(store.take_awaited_run(run.clone()));
        assert!(
            is_there(&store),
            "a list that has it not says nothing of the next"
        );

        store.apply_run_deleted(&run.id);
        store.apply_run_update(run.clone());
        assert!(!is_there(&store), "one run read");
        store.apply_runs_snapshot(vec![run.clone()]);
        assert!(!is_there(&store), "a list read");

        assert!(store.status_notice.is_none());
        assert!(!store.take_awaited_run(run.clone()));
        let told = store.status_notice.map(|notice| notice.message);
        assert_eq!(told, Some(format!("Deleted run {}.", run.id.short_id())));
    }

    #[test]
    fn a_torn_off_tab_leaves_the_main_window_and_comes_back_to_it() {
        let mut store = preview_store();
        let run = store.runs.first().expect("run").id.clone();
        store.show_run(run.as_str());
        let tab_before = store
            .active_session()
            .and_then(|s| s.active_tab())
            .expect("active tab")
            .id
            .clone();
        let in_main = |store: &DesktopStore| {
            let session = store.active_session().expect("session");
            session.open_tabs.iter().any(|tab| tab.id == tab_before)
        };
        let outcome = store.toggle_tear_off(None, WindowOrigin::Main);
        let TearOffToggleOutcome::Open { tear_off_id, .. } = outcome else {
            panic!("expected tear-off open, got {outcome:?}");
        };
        assert!(!in_main(&store));
        assert!(store.runs_on_show().contains(&run));

        let mut moved = store.active_run().expect("run").clone();
        moved.revision += 1;
        store.apply_run_update(moved);
        assert!(!in_main(&store), "a run that moves stays in its window");
        store.apply_runs_snapshot(store.runs.clone());
        assert!(!in_main(&store), "a list read again leaves it there");

        let closed = store.toggle_tear_off(None, WindowOrigin::TearOff(tear_off_id));
        assert!(matches!(closed, TearOffToggleOutcome::Closed { .. }));
        assert!(in_main(&store));
    }

    #[test]
    fn a_tab_cuts_a_long_name_after_a_word_and_says_so() {
        let cut = |text: &str| cut_at_a_word(text, 12);
        assert_eq!(cut("retry backoff"), "retry…");
        assert_eq!(cut("retry again"), "retry again");
        assert_eq!(cut("incomprehensibilities"), "incomprehens…");
    }

    #[test]
    fn switching_daemon_clears_what_the_other_one_held() {
        let mut store = preview_store();
        assert!(!store.search_palette("PAY-142").is_empty());

        let next_daemon = DaemonOption {
            id: "remote:https://team.example:8443".to_string(),
            label: "team.example".to_string(),
            is_remote: true,
            is_preview: false,
        };
        let _ = store.apply_daemon_switched(next_daemon);
        assert!(store.runs.is_empty());
        assert!(store.search_palette("PAY-142").is_empty());
    }
}
