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
use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_protocol::views::{
    DaemonStatusView, DecisionSummaryView, DecisionView, RunView, SubscriptionEvent, VoiceMessage,
    WorkflowSummaryView,
};

use crate::actions::PRIMARY_MOD_LABEL;
use crate::geometry::{
    PersistedWorkspaceGeometry, WindowGeometry, MAX_BOTTOM_DOCK_PX, MAX_LEFT_DOCK_PX,
    MAX_RIGHT_DOCK_PX, MIN_BOTTOM_DOCK_PX, MIN_LEFT_DOCK_PX, MIN_RIGHT_DOCK_PX,
};
use crate::preview::build_preview_dataset;
use crate::theme::DesktopTheme;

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

/// Synthetic session identifier used when no runs exist yet.
pub const OVERVIEW_SESSION_ID: &str = "workspace";

/// Descriptor of a daemon target surfaced in the titlebar switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonOption {
    pub id: String,
    pub label: String,
    pub is_remote: bool,
    pub is_preview: bool,
}

/// Registered repository project returned by `project.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub name: String,
    pub path: String,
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
            title: format!("Session r/{short}"),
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

    /// Short glyph displayed beside the tab title.
    #[must_use]
    pub const fn glyph(&self) -> &'static str {
        match self.kind {
            TabKind::PlanReview { .. } => "◆",
            TabKind::Session { .. } => "●",
            TabKind::File { .. } => "≡",
            TabKind::Workflow { .. } => "◇",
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
                output: output.into(),
            },
            text,
            expanded: false,
        }
    }

    /// Converts a protocol [`VoiceMessage`] into a structured [`VoiceEntry`].
    #[must_use]
    pub fn from_protocol(msg: VoiceMessage) -> Self {
        match msg.kind.as_str() {
            "steer" | "human" => Self::steer(msg.seq, msg.text),
            "tool" | "tool_call" | "tool_result" => {
                let mut parts = msg.text.splitn(2, ' ');
                let tool = parts.next().unwrap_or("Tool").to_string();
                let rest = parts.next().unwrap_or("").to_string();
                Self::tool(msg.seq, tool, rest.clone(), "ok", rest)
            }
            "system" | "status" => Self {
                seq: msg.seq,
                kind: VoiceEntryKind::SystemNotice,
                text: msg.text,
                expanded: false,
            },
            _ => Self::agent(msg.seq, msg.text),
        }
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
    pub note_drafts: BTreeMap<String, String>,
    pub question_answers: BTreeMap<String, String>,
    pub opened_places: BTreeSet<String>,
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
            } else if self.active_tab_index >= self.open_tabs.len() {
                self.active_tab_index = self.open_tabs.len() - 1;
            }
        }
    }
}

/// Active torn-off native window descriptor.
#[derive(Debug, Clone)]
pub struct TornOffTab {
    pub tear_off_id: u64,
    pub session_id: String,
    pub tab: EditorTab,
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
    pub source_window: WindowOrigin,
    pub review_rev: u64,
    pub daemon_id: String,
    pub armed_at: Instant,
    pub unopened_places: Vec<String>,
    pub unopened_acknowledged: bool,
    pub note_count: usize,
    pub consequence: String,
    pub adjustment_text: String,
    pub submitting: bool,
}

/// Exact reason why a Layer 2 confirmation submission was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationBlockReason {
    NotArmed,
    FocusOutsideDialog,
    WrongSourceWindow,
    KeyRepeatIgnored,
    ArmLockActive,
    UnopenedNotAcknowledged,
    StaleReviewRevision,
    DaemonSwitched,
    AlreadySubmitting,
}

/// Subtle transient banner shown inside the status strip without stealing focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusNotice {
    pub message: String,
    pub is_error: bool,
}

/// Group classification inside the `Cmd+K` Raycast-style palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteGroup {
    Sessions,
    Decisions,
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

    pub active_daemon: DaemonOption,
    pub available_daemons: Vec<DaemonOption>,
    pub connection_state: ConnectionState,
    pub latency_ms: Option<u64>,
    pub daemon_status: Option<DaemonStatusView>,
    pub operational_state: OperationalState,
    pub status_notice: Option<StatusNotice>,

    pub projects: Vec<ProjectEntry>,
    pub runs: Vec<RunView>,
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
    pub palette_query: String,
    pub palette_selected_index: usize,
    pub palette_actions_open: bool,
    pub daemon_popover_open: bool,
    pub pending_popover_open: bool,
    pub context_menu_run: Option<RunId>,

    pub next_tear_off_id: u64,
    pub torn_off_tabs: BTreeMap<u64, TornOffTab>,
    pub review_rev: u64,
    pub armed_confirmation: Option<ArmedConfirmation>,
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
        let theme = DesktopTheme::new(geom.theme_mode, gpui::WindowAppearance::Dark, geom.zoom);

        let mut store = Self {
            theme,
            last_appearance: gpui::WindowAppearance::Dark,
            geometry_path,
            main_window_geometry: geom.main_window,
            tearoff_window_geometry: geom.tearoff_window,
            active_daemon,
            available_daemons,
            connection_state: if is_preview {
                ConnectionState::Preview
            } else {
                ConnectionState::Connecting
            },
            latency_ms: if is_preview { Some(1) } else { None },
            daemon_status: None,
            operational_state: if is_preview {
                OperationalState::Normal
            } else {
                OperationalState::Loading
            },
            status_notice: None,
            projects: Vec::new(),
            runs: Vec::new(),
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
            palette_query: String::new(),
            palette_selected_index: 0,
            palette_actions_open: false,
            daemon_popover_open: false,
            pending_popover_open: false,
            context_menu_run: None,
            next_tear_off_id: 1,
            torn_off_tabs: BTreeMap::new(),
            review_rev: 1,
            armed_confirmation: None,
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
        self.workflows = data.workflows;
        self.loaded_decisions = data.decisions;
        self.voice_streams = data.voice;
        self.file_trees = data.files;
        self.cached_file_contents = data.file_contents;
        self.apply_runs_snapshot(data.runs);
        self.connection_state = ConnectionState::Preview;
        self.operational_state = OperationalState::Normal;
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

    /// Total count of open pending decisions across all runs on the active daemon.
    #[must_use]
    pub fn pending_decision_count(&self) -> usize {
        self.open_decisions.values().map(Vec::len).sum()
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

    /// Returns the local git worktree path of the active run when connected locally.
    #[must_use]
    pub fn active_local_worktree(&self) -> Option<PathBuf> {
        if self.active_daemon.is_remote {
            return None;
        }
        if let Some(run) = self.active_run() {
            if let Some(tree) = run.trees.first() {
                let p = PathBuf::from(&tree.path);
                if p.is_dir() {
                    return Some(p);
                }
            }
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
        self.active_session_id = session_id.to_string();
        self.context_menu_run = None;
        self.refresh_active_worktree_files();
        self.persist_geometry();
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

    /// Opens a file tab inside the active session and records it in continuity state.
    pub fn open_file_tab(&mut self, path: String, line: Option<u32>) {
        let worktree = self.active_local_worktree();
        if !self.cached_file_contents.contains_key(&path) {
            if let Some(content) = read_worktree_file_preview(worktree.as_deref(), &path) {
                self.cached_file_contents.insert(path.clone(), content);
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
            .map(|d| format!("Plan - {}", d.node))
            .unwrap_or_else(|| format!("Plan - {}", short_decision_id(decision_id)));
        let tab = EditorTab::plan_review(run_id.clone(), decision_id.clone(), label);
        let session = self.active_session_mut();
        session.open_or_focus_tab(tab);
        self.pending_popover_open = false;
    }

    /// Opens a workflow YAML tab inside the active session.
    pub fn open_workflow_tab(&mut self, name: String) {
        let session = self.active_session_mut();
        session.open_or_focus_tab(EditorTab::workflow(name));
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

    /// Marks `place` as opened/viewed for the active session.
    pub fn mark_place_opened(&mut self, place: impl Into<String>) {
        self.active_session_mut().opened_places.insert(place.into());
    }

    /// Updates a passage-keyed note draft and invalidates any armed confirmation.
    pub fn set_note_draft(&mut self, passage_key: String, text: String) {
        self.active_session_mut()
            .note_drafts
            .insert(passage_key, text);
        self.invalidate_review_arm();
    }

    /// Updates a structured question answer and invalidates any armed confirmation.
    pub fn set_question_answer(&mut self, question_id: String, answer: String) {
        self.active_session_mut()
            .question_answers
            .insert(question_id, answer);
        self.invalidate_review_arm();
    }

    /// Updates the unsent steer composer draft for the active session.
    pub fn set_steer_draft(&mut self, text: String) {
        self.active_session_mut().steer_draft = text;
    }

    /// Updates scroll and cursor position for the active session.
    pub fn set_scroll_and_cursor(&mut self, scroll_offset: usize, line: usize, col: usize) {
        let session = self.active_session_mut();
        session.scroll_offset = scroll_offset;
        session.cursor_line = line.max(1);
        session.cursor_col = col.max(1);
    }

    /// Applies a full `run.list` snapshot while preserving every session's continuity state
    /// (open tabs, open file, scroll offset, cursor, steer drafts, and note drafts).
    pub fn apply_runs_snapshot(&mut self, runs: Vec<RunView>) {
        self.runs = runs;
        self.open_decisions.clear();
        for run in &self.runs {
            let open: Vec<DecisionSummaryView> =
                run.decisions.iter().filter(|d| d.open).cloned().collect();
            if !open.is_empty() {
                self.open_decisions.insert(run.id.clone(), open);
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

        let live_ids: BTreeSet<String> = self
            .runs
            .iter()
            .map(|r| r.id.as_str().to_string())
            .collect();
        self.session_tabs.retain(|id| live_ids.contains(id));

        if self.active_session_id == OVERVIEW_SESSION_ID
            || !live_ids.contains(&self.active_session_id)
        {
            if let Some(first_waiting) = self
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

        if self.runs.is_empty() && !self.active_daemon.is_preview {
            self.operational_state = OperationalState::Empty;
        } else if matches!(
            self.operational_state,
            OperationalState::Loading | OperationalState::Empty
        ) {
            self.operational_state = OperationalState::Normal;
        }
        self.refresh_active_worktree_files();
    }

    /// Applies a single live `RunView` update without clobbering any local editor/draft continuity.
    pub fn apply_run_update(&mut self, run: RunView) {
        let open: Vec<DecisionSummaryView> =
            run.decisions.iter().filter(|d| d.open).cloned().collect();
        if open.is_empty() {
            self.open_decisions.remove(&run.id);
        } else {
            self.open_decisions.insert(run.id.clone(), open);
        }

        let key = run.id.as_str().to_string();
        if let Some(existing) = self.runs.iter_mut().find(|r| r.id == run.id) {
            if run.revision >= existing.revision {
                *existing = run.clone();
            }
        } else {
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
        if self.active_session_id == OVERVIEW_SESSION_ID {
            self.active_session_id = run.id.as_str().to_string();
        }
        if matches!(
            self.operational_state,
            OperationalState::Loading | OperationalState::Empty
        ) {
            self.operational_state = OperationalState::Normal;
        }
    }

    /// Applies a loaded full [`DecisionView`].
    pub fn apply_decision_loaded(&mut self, decision: DecisionView) {
        if let Some(prev) = self.loaded_decisions.get(&decision.id) {
            if prev != &decision {
                self.invalidate_review_arm();
            }
        }
        self.loaded_decisions.insert(decision.id.clone(), decision);
    }

    /// Applies one decoded server-pushed [`SubscriptionEvent`].
    pub fn apply_subscription_event(&mut self, event: SubscriptionEvent) {
        match event {
            SubscriptionEvent::RunChanged { change, .. } => {
                self.apply_run_update(change.snapshot);
            }
            SubscriptionEvent::RunVoice {
                run_id, message, ..
            } => {
                self.append_voice_entry(run_id, VoiceEntry::from_protocol(message));
            }
            SubscriptionEvent::DecisionsChanged {
                run_id, decisions, ..
            } => {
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
            SubscriptionEvent::MergeQueueChanged { .. }
            | SubscriptionEvent::InitiativesChanged { .. } => {}
        }
    }

    /// Appends one voice entry to `run_id`, capping stream length cleanly.
    pub fn append_voice_entry(&mut self, run_id: RunId, entry: VoiceEntry) {
        let stream = self.voice_streams.entry(run_id).or_default();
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
        self.active_daemon = daemon.clone();
        self.daemon_popover_open = false;
        self.pending_popover_open = false;
        self.context_menu_run = None;
        self.runs.clear();
        self.workflows.clear();
        self.projects.clear();
        self.open_decisions.clear();
        self.loaded_decisions.clear();
        self.voice_streams.clear();
        self.file_trees.clear();
        self.cached_file_contents.clear();
        self.sessions.clear();
        self.session_tabs.clear();
        self.sessions.insert(
            OVERVIEW_SESSION_ID.to_string(),
            SessionContinuity::new(OVERVIEW_SESSION_ID),
        );
        self.active_session_id = OVERVIEW_SESSION_ID.to_string();
        if daemon.is_preview {
            self.load_preview_dataset();
        } else {
            self.connection_state = ConnectionState::Connecting;
            self.operational_state = OperationalState::Loading;
        }
        closed_handles
    }

    /// Updates registered projects from `project.list` `"name=path"` items.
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
        self.torn_off_tabs.insert(
            tear_off_id,
            TornOffTab {
                tear_off_id,
                session_id: session_id.clone(),
                tab: tab.clone(),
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
    pub fn register_tear_off_handle(&mut self, tear_off_id: u64, handle: AnyWindowHandle) {
        if let Some(entry) = self.torn_off_tabs.get_mut(&tear_off_id) {
            entry.window_handle = Some(handle);
        }
    }

    /// Canonical tear-off close path (invoked by `Cmd+Shift+O`, button click, or native OS close).
    ///
    /// Returns the tab to its originating session pane and immediately disarms any Layer 2
    /// confirmation that was armed from `WindowOrigin::TearOff(tear_off_id)`.
    pub fn close_tear_off(&mut self, tear_off_id: u64) -> Option<TornOffTab> {
        let removed = self.torn_off_tabs.remove(&tear_off_id)?;
        if self
            .armed_confirmation
            .as_ref()
            .is_some_and(|arm| arm.source_window == WindowOrigin::TearOff(tear_off_id))
        {
            self.armed_confirmation = None;
        }
        let session = self
            .sessions
            .entry(removed.session_id.clone())
            .or_insert_with(|| SessionContinuity::new(removed.session_id.clone()));
        session.open_or_focus_tab(removed.tab.clone());
        Some(removed)
    }

    /// Arms the Layer 2 confirmation modal for `(run_id, decision_id, option)` strictly scoped
    /// to `source_window`, current `review_rev`, and active daemon.
    pub fn arm_confirmation(
        &mut self,
        run_id: RunId,
        decision_id: DecisionId,
        option: OptionId,
        source_window: WindowOrigin,
        now: Instant,
    ) {
        let opened = self
            .sessions
            .get(run_id.as_str())
            .map(|s| s.opened_places.clone())
            .unwrap_or_default();
        let (unopened_places, note_count, consequence) = if let Some(dec) =
            self.loaded_decisions.get(&decision_id)
        {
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
            let entry_desc = dec
                .menu
                .iter()
                .find(|m| m.option == option)
                .map(|m| {
                    if let Some(ref to) = m.to_node {
                        let count = m.next_task_count.unwrap_or(0);
                        let noun = if count == 1 { "task" } else { "tasks" };
                        format!("Proceeds to `{to}` with {count} {noun} queued.")
                    } else {
                        format!("Resolves `{}` with option `{}`.", dec.node, option)
                    }
                })
                .unwrap_or_else(|| format!("Resolves `{}` with option `{}`.", dec.node, option));
            (unopened, dec.notes.len(), entry_desc)
        } else {
            (
                Vec::new(),
                0,
                format!(
                    "Resolves decision `{}` with option `{}`.",
                    short_decision_id(&decision_id),
                    option
                ),
            )
        };

        self.armed_confirmation = Some(ArmedConfirmation {
            run_id,
            decision_id,
            option,
            source_window,
            review_rev: self.review_rev,
            daemon_id: self.active_daemon.id.clone(),
            armed_at: now,
            unopened_places,
            unopened_acknowledged: false,
            note_count,
            consequence,
            adjustment_text: String::new(),
            submitting: false,
        });
    }

    /// Updates optional adjustment instructions attached to an armed confirmation.
    pub fn set_confirmation_adjustment_text(&mut self, text: String) {
        if let Some(ref mut arm) = self.armed_confirmation {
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

    /// Advances `review_rev` and immediately dismisses any armed confirmation (called on
    /// note edits, answer edits, decision revisions, or daemon switches).
    pub fn invalidate_review_arm(&mut self) {
        self.review_rev = self.review_rev.saturating_add(1);
        self.armed_confirmation = None;
    }

    /// Enforces all four confirmation safety invariants before allowing `decision.resolve`.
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
        if arm.submitting {
            return Err(ConfirmationBlockReason::AlreadySubmitting);
        }
        if arm.daemon_id != self.active_daemon.id {
            return Err(ConfirmationBlockReason::DaemonSwitched);
        }
        if arm.review_rev != self.review_rev {
            return Err(ConfirmationBlockReason::StaleReviewRevision);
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
        Ok(arm)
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

    /// Scans the active local worktree (when not already populated by preview) so the left
    /// Files dock and `Cmd+K` fuzzy file search operate on real worktree files.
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
                preview_title: format!("Session r/{short}"),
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

        if let Some(files) = self.file_trees.get(&self.active_session_id) {
            for f in files {
                let preview_lines = self
                    .cached_file_contents
                    .get(&f.path)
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

        for wf in &self.workflows {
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

        let commands: Vec<(&str, &str, String, PaletteCommand)> = vec![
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
            (
                "State: Normal",
                "Switch operational preview state to normal",
                "state".to_string(),
                PaletteCommand::SetStateNormal,
            ),
            (
                "State: Empty",
                "Preview calm empty workstation state",
                "state".to_string(),
                PaletteCommand::SetStateEmpty,
            ),
            (
                "State: Loading",
                "Preview skeleton loading workstation state",
                "state".to_string(),
                PaletteCommand::SetStateLoading,
            ),
            (
                "State: Error",
                "Preview daemon disconnect error state",
                "state".to_string(),
                PaletteCommand::SetStateError,
            ),
            (
                "State: Read-only",
                "Preview RBAC read-only observer state",
                "state".to_string(),
                PaletteCommand::SetStateReadOnly,
            ),
            (
                "State: Round 3",
                "Preview round 3 revision notice state",
                "state".to_string(),
                PaletteCommand::SetStateRound3,
            ),
            (
                "State: Policy Off",
                "Preview organization policy-disabled notice",
                "state".to_string(),
                PaletteCommand::SetStatePolicyOff,
            ),
        ];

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

/// Returns the trailing 6 characters of a [`DecisionId`] for compact UI labels.
#[must_use]
pub fn short_decision_id(id: &DecisionId) -> &str {
    let s = id.as_str();
    let skip = s.len().saturating_sub(6);
    s.get(skip..).unwrap_or(s)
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
            format!("Plan - {}", open_dec.node),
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

fn scan_worktree_files(root: &Path) -> Vec<WorktreeFileEntry> {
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

        let outcome = store.toggle_tear_off(None, WindowOrigin::Main);
        let tear_off_id = match outcome {
            TearOffToggleOutcome::Open { tear_off_id, .. } => tear_off_id,
            other => panic!("expected tear-off open, got {other:?}"),
        };

        let t0 = Instant::now();
        store.arm_confirmation(
            run.id.clone(),
            dec.id.clone(),
            approve.clone(),
            WindowOrigin::TearOff(tear_off_id),
            t0,
        );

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

        // 5. Closing the tear-off via canonical toggle immediately disarms the tear-off confirmation.
        let closed = store.toggle_tear_off(None, WindowOrigin::TearOff(tear_off_id));
        assert!(matches!(closed, TearOffToggleOutcome::Closed { .. }));
        assert!(store.armed_confirmation.is_none());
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
