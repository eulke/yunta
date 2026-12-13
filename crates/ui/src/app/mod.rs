//! Host-independent [`YuntaApp`] implementing [`surco_core::App`].
//!
//! Renders all interactive screens (`Runs`, `StartForm`, `RunMap`,
//! `PlanReview`, `LiveSession`, `DaemonStatus`, `Today`, `Work`, `Health`,
//! `Knowledge`, `Settings`, `WorkflowEditor`) strictly from protocol views
//! and `yunta-render` pieces, emitting declarative [`Effect`] requests for
//! host performers.
//!
//! Its map:
//! - `desktop`: Desktop continuity, `Cmd+K` session switcher, OS notifications, and file handoff.
//! - `runs`: Runs list with canonical visual-order selection and Start Form (workflow, gates, inputs).
//! - `run_map`: Run Map node inspection and lifecycle actions, Live Session, and Daemon Status.
//! - `workspace`: 3-layer workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, `Settings`) and Workflow Editor.

mod desktop;
mod run_map;
mod runs;
mod workspace;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use surco_core::components::{Code, Legend, Overlay, Prose, Sight};
use surco_core::{
    App, Ask, Doc, Input, Key, Leaving, Mark, Noted, NotifyAction, PartId, Posture, Region, Screen,
    Step, Stroke, View,
};
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionGetParams, KnowledgeSearchHit, MergeQueueStatusView, PolicyStatusView,
};
use yunta_protocol::views::{
    DaemonStatusView, ProviderStatusView, RunView, VoiceMessage, WorkflowSourceView,
    WorkflowSummaryView,
};

use crate::controls::{ActionBar, ActionButton, NamedField};
use crate::desktop_state::{
    render_daemon_popover_doc, render_desktop_chrome, render_session_switcher_doc,
    DesktopContinuityState, DesktopDaemonOption,
};
use crate::editor::WorkflowEditorState;
use crate::intent::{Effect, News};
use crate::plan_review::{PlanAction, PlanReviewState};
use crate::workspace_views::{
    render_evidence_drawer_doc, render_workspace_chrome, EvidenceDrawerState, SettingsScope,
};
use desktop::DesktopSessionViewSnapshot;

pub use run_map::LiveSessionState;
pub use runs::{StartFormFocus, StartFormState};

/// Maximum ephemeral voice lines retained in memory for the live session view.
const MAX_VOICE_LINES: usize = 200;

/// Starting screen requested when launching the interactive terminal UI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InitialView {
    /// Default runs list overview (`yunta`).
    #[default]
    Runs,
    /// Open directly on a specific run's route map (`yunta status <run>`).
    Run(RunId),
    /// Open directly on a specific run's open decision (`yunta decide <run>`).
    Decide(RunId),
}

/// Active screen in [`YuntaApp`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenId {
    Runs,
    StartForm,
    RunMap,
    PlanReview,
    LiveSession,
    DaemonStatus,
    Today,
    Work,
    Health,
    Knowledge,
    Settings,
    WorkflowEditor,
}

/// Host-independent Yunta interactive application built on [`surco_core::App`].
#[derive(Debug, Clone)]
pub struct YuntaApp {
    pub screen: ScreenId,
    pub posture: Posture,
    pub bootstrapped: bool,
    pub runs: Vec<RunView>,
    pub selected_run: usize,
    pub selected_node: usize,
    pub resume_runner_index: Option<usize>,
    pub workflows: Vec<WorkflowSummaryView>,
    pub workflow_details: BTreeMap<String, WorkflowSourceView>,
    pub active_run: Option<RunView>,
    pub plan_review: Option<PlanReviewState>,
    pub start_form: StartFormState,
    pub live_session: LiveSessionState,
    pub voice: VecDeque<VoiceMessage>,
    pub daemon_status: Option<DaemonStatusView>,
    pub providers: Vec<ProviderStatusView>,
    pub policy_status: Option<PolicyStatusView>,
    pub metrics_summary: Option<MetricsSummaryView>,
    pub metrics_flaky: Vec<FlakyTestRecord>,
    pub knowledge_sources: Vec<KnowledgeSourceSpec>,
    pub knowledge_query: String,
    pub knowledge_hits: Vec<KnowledgeSearchHit>,
    pub knowledge_selected: usize,
    pub learning_proposals: Vec<LearningProposal>,
    pub merge_queue: Option<MergeQueueStatusView>,
    pub initiatives: Vec<InitiativeView>,
    pub projects: Vec<String>,
    pub today_selected: usize,
    pub work_selected: usize,
    pub project_config_source: String,
    pub project_config_revision: Option<String>,
    pub project_config_loaded: bool,
    pub project_config_dirty: bool,
    pub person_config_source: String,
    pub person_config_revision: Option<String>,
    pub person_config_loaded: bool,
    pub person_config_dirty: bool,
    pub settings_editing: bool,
    pub settings_edit_line: String,
    pub work_filter: String,
    pub settings_scope: SettingsScope,
    pub workflow_editor: Option<WorkflowEditorState>,
    pub pending_editor_workflow: Option<String>,
    pub drawer: Option<EvidenceDrawerState>,
    pub focused_part_id: Option<String>,
    pub restore_focus_part: Option<String>,
    pub main_scroll: usize,
    pub current_route: String,
    pub desktop: DesktopContinuityState,
    pub desktop_is_remote: bool,
    pub available_daemons: Vec<DesktopDaemonOption>,
    pub daemon_popover_anchor: Option<PartId>,
    pub session_switcher_open: bool,
    pub session_switcher_query: String,
    pub notified_decisions: BTreeSet<DecisionId>,
    pub pushed_open_decisions: BTreeMap<DecisionId, RunId>,
    desktop_session_views: BTreeMap<String, DesktopSessionViewSnapshot>,
    pub(super) pending_open_run: Option<RunId>,
    pub(super) pending_open_decision_run: Option<RunId>,
    pub last_error: Option<ProtocolError>,
    pub notice: Option<String>,
}

impl Default for YuntaApp {
    fn default() -> Self {
        Self::new()
    }
}

impl YuntaApp {
    /// Creates a new application starting on the Runs screen (Terminal default).
    #[must_use]
    pub fn new() -> Self {
        Self {
            screen: ScreenId::Runs,
            posture: Posture::Terminal,
            bootstrapped: false,
            runs: Vec::new(),
            selected_run: 0,
            selected_node: 0,
            resume_runner_index: None,
            workflows: Vec::new(),
            workflow_details: BTreeMap::new(),
            active_run: None,
            plan_review: None,
            start_form: StartFormState::default(),
            live_session: LiveSessionState::default(),
            voice: VecDeque::new(),
            daemon_status: None,
            providers: Vec::new(),
            policy_status: None,
            metrics_summary: None,
            metrics_flaky: Vec::new(),
            knowledge_sources: Vec::new(),
            knowledge_query: String::new(),
            knowledge_hits: Vec::new(),
            knowledge_selected: 0,
            learning_proposals: Vec::new(),
            merge_queue: None,
            initiatives: Vec::new(),
            projects: Vec::new(),
            today_selected: 0,
            work_selected: 0,
            project_config_source: String::new(),
            project_config_revision: None,
            project_config_loaded: false,
            project_config_dirty: false,
            person_config_source: String::new(),
            person_config_revision: None,
            person_config_loaded: false,
            person_config_dirty: false,
            settings_editing: false,
            settings_edit_line: String::new(),
            work_filter: String::new(),
            settings_scope: SettingsScope::Person,
            workflow_editor: None,
            pending_editor_workflow: None,
            drawer: None,
            focused_part_id: None,
            restore_focus_part: None,
            main_scroll: 0,
            current_route: "/runs".to_string(),
            desktop: DesktopContinuityState::new("local-daemon", "Today"),
            desktop_is_remote: false,
            available_daemons: Vec::new(),
            daemon_popover_anchor: None,
            session_switcher_open: false,
            session_switcher_query: String::new(),
            notified_decisions: BTreeSet::new(),
            pushed_open_decisions: BTreeMap::new(),
            desktop_session_views: BTreeMap::new(),
            pending_open_run: None,
            pending_open_decision_run: None,
            last_error: None,
            notice: None,
        }
    }

    /// Creates a new terminal application opening directly on `initial`.
    #[must_use]
    pub fn with_initial_view(initial: InitialView) -> Self {
        let mut app = Self::new();
        match initial {
            InitialView::Runs => {}
            InitialView::Run(run_id) => {
                app.screen = ScreenId::RunMap;
                app.current_route = format!("/runs/{run_id}");
                app.pending_open_run = Some(run_id);
            }
            InitialView::Decide(run_id) => {
                app.screen = ScreenId::RunMap;
                app.current_route = format!("/runs/{run_id}");
                app.pending_open_run = Some(run_id.clone());
                app.pending_open_decision_run = Some(run_id);
            }
        }
        app
    }

    /// Creates a new application configured for browser [`Posture::Web`] starting on `Today`.
    #[must_use]
    pub fn new_web() -> Self {
        let mut app = Self::new();
        app.posture = Posture::Web;
        app.screen = ScreenId::Today;
        app.current_route = "/today".to_string();
        app
    }

    /// Navigates by browser/desktop URL route without loops.
    pub fn navigate_to_route(&mut self, route: &str) {
        let parsed = crate::router::parse_app_route(route);
        let canonical = parsed.canonical_path();
        if self.current_route == canonical
            && !matches!(
                parsed,
                crate::router::AppRoute::Work { filter: Some(_) }
                    | crate::router::AppRoute::Knowledge { query: Some(_) }
                    | crate::router::AppRoute::Settings { scope: Some(_) }
            )
        {
            return;
        }
        self.current_route = canonical;
        match parsed {
            crate::router::AppRoute::Today => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = ScreenId::Today;
            }
            crate::router::AppRoute::Work { filter } => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                if let Some(f) = filter {
                    self.work_filter = f;
                }
                self.screen = ScreenId::Work;
            }
            crate::router::AppRoute::Health => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = ScreenId::Health;
            }
            crate::router::AppRoute::Knowledge { query } => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                if let Some(q) = query {
                    self.knowledge_query = q;
                }
                self.screen = ScreenId::Knowledge;
            }
            crate::router::AppRoute::Settings { scope } => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                if let Some(s) = scope {
                    self.settings_scope = s;
                }
                self.screen = ScreenId::Settings;
            }
            crate::router::AppRoute::Editor => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                drop(self.open_workflow_editor());
            }
            crate::router::AppRoute::Daemon => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = ScreenId::DaemonStatus;
            }
            crate::router::AppRoute::Run(_) => self.screen = ScreenId::RunMap,
            crate::router::AppRoute::Decision(_) => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = if self.plan_review.is_some() {
                    ScreenId::PlanReview
                } else {
                    ScreenId::Today
                };
            }
            crate::router::AppRoute::Runs => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = ScreenId::Runs;
            }
        }
    }

    /// Opens an on-demand Layer 3 evidence drawer remembering `origin_part_id`.
    pub fn open_drawer(
        &mut self,
        title: impl Into<String>,
        origin_part_id: impl Into<String>,
        body: impl Into<String>,
    ) {
        let origin = origin_part_id.into();
        self.focused_part_id = Some(origin.clone());
        self.drawer = Some(EvidenceDrawerState {
            title: title.into(),
            origin_part_id: origin,
            body: body.into(),
        });
    }

    /// Closes the active evidence drawer and restores focus to its exact triggering `PartId`.
    pub fn close_drawer(&mut self) {
        if let Some(d) = self.drawer.take() {
            self.restore_focus_part = Some(d.origin_part_id.clone());
            self.focused_part_id = Some(d.origin_part_id);
        }
    }

    /// Initial load effects emitted when a host starts the application.
    #[must_use]
    pub fn initial_effects() -> Vec<Effect> {
        vec![
            Effect::ListRuns { all: true },
            Effect::ListWorkflows,
            Effect::GetDaemonStatus,
            Effect::GetProviderStatus,
        ]
    }

    pub(super) fn ordered_run_ids(&self) -> Vec<RunId> {
        yunta_render::views::ordered_runs(&self.runs)
            .into_iter()
            .map(|r| r.id.clone())
            .collect()
    }

    pub(super) fn selected_list_run(&self) -> Option<&RunView> {
        let ordered = yunta_render::views::ordered_runs(&self.runs);
        ordered.get(self.selected_run).copied()
    }

    pub(super) fn selected_run_view(&self) -> Option<&RunView> {
        self.active_run
            .as_ref()
            .or_else(|| self.selected_list_run())
    }

    fn handle_news(&mut self, news: News) -> Step<Effect> {
        self.last_error = None;
        match news {
            News::RunsLoaded(runs) => {
                let prev_selected_id = self.selected_list_run().map(|r| r.id.clone());
                self.runs = runs;
                self.pushed_open_decisions.retain(|dec_id, run_id| {
                    self.runs.iter().any(|r| {
                        &r.id == run_id && r.decisions.iter().any(|d| &d.id == dec_id && d.open)
                    })
                });
                if let Some(prev_id) = prev_selected_id {
                    let ordered = self.ordered_run_ids();
                    if let Some(pos) = ordered.iter().position(|id| id == &prev_id) {
                        self.selected_run = pos;
                    } else if !ordered.is_empty() {
                        self.selected_run = self.selected_run.min(ordered.len() - 1);
                    } else {
                        self.selected_run = 0;
                    }
                } else if self.selected_run >= self.runs.len() && !self.runs.is_empty() {
                    self.selected_run = self.runs.len() - 1;
                }
                self.sync_desktop_pending_and_notify(Step::handled())
            }
            News::WorkflowsLoaded(wfs) => {
                let target_name = wfs
                    .get(self.start_form.workflow_index)
                    .or_else(|| wfs.first())
                    .map(|w| w.name.clone());
                if self.start_form.workflow_index >= wfs.len() && !wfs.is_empty() {
                    self.start_form.workflow_index = 0;
                }
                self.workflows = wfs;
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.set_available_workflows(&self.workflows);
                }
                if let Some(name) = target_name {
                    return Step::handled().with_effect(Effect::GetWorkflow { name });
                }
                Step::handled()
            }
            News::WorkflowLoaded(wf) => {
                let wf_name = wf.name.clone();
                self.workflow_details.insert(wf_name.clone(), wf.clone());
                let requested = self.pending_editor_workflow.as_deref() == Some(wf_name.as_str());
                let replacing_placeholder = self.screen == ScreenId::WorkflowEditor
                    && self.workflow_editor.as_ref().is_some_and(|ed| {
                        !ed.dirty && ed.workflow_name == "draft" && ed.revision == "initial"
                    });
                if requested || replacing_placeholder {
                    let mut ed = WorkflowEditorState::open(wf);
                    ed.set_available_projects(&self.projects);
                    ed.set_available_workflows(&self.workflows);
                    self.workflow_editor = Some(ed);
                    if requested {
                        self.pending_editor_workflow = None;
                    }
                }
                Step::handled()
            }
            News::RunStarted(run) | News::DecisionResolved(run) => {
                let same_run = self.active_run.as_ref().is_some_and(|cur| cur.id == run.id);
                if !same_run {
                    self.voice.clear();
                    self.selected_node = 0;
                    self.resume_runner_index = None;
                }
                let run_id = run.id.clone();
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.upsert_run(run, true);
                if let Some(active) = &self.active_run {
                    if self.selected_node >= active.route.nodes.len()
                        && !active.route.nodes.is_empty()
                    {
                        self.selected_node = active.route.nodes.len() - 1;
                    }
                }
                let open_dec = self
                    .active_run
                    .as_ref()
                    .and_then(|r| r.decisions.iter().find(|d| d.open).map(|d| d.id.clone()));
                self.plan_review = None;
                self.screen = ScreenId::RunMap;
                let mut step = Step::handled();
                if let Some(decision_id) = open_dec {
                    step = step.with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
                }
                self.sync_desktop_pending_and_notify(step)
            }
            News::RunLoaded(run) => {
                let same_run = self.active_run.as_ref().is_some_and(|cur| cur.id == run.id);
                let explicit_open = self.pending_open_run.as_ref() == Some(&run.id);
                if explicit_open {
                    self.pending_open_run = None;
                }
                let set_active = explicit_open || same_run || self.active_run.is_none();
                if set_active && !same_run {
                    self.voice.clear();
                    self.plan_review = None;
                    self.selected_node = 0;
                    self.resume_runner_index = None;
                }
                let run_id = run.id.clone();
                self.upsert_run(run, set_active);
                if let Some(active) = &self.active_run {
                    if self.selected_node >= active.route.nodes.len()
                        && !active.route.nodes.is_empty()
                    {
                        self.selected_node = active.route.nodes.len() - 1;
                    }
                }
                if explicit_open {
                    self.screen = ScreenId::RunMap;
                    if !same_run {
                        self.plan_review = None;
                    }
                }
                let open_dec = set_active
                    .then(|| {
                        self.active_run
                            .as_ref()
                            .and_then(|r| r.decisions.iter().find(|d| d.open).map(|d| d.id.clone()))
                    })
                    .flatten();
                let mut step = Step::handled();
                if let Some(decision_id) = open_dec {
                    let already_loaded_same = self
                        .plan_review
                        .as_ref()
                        .is_some_and(|pr| pr.decision.id == decision_id);
                    let editing_draft = self.plan_review.as_ref().is_some_and(|pr| {
                        pr.note_draft.is_some() || pr.confirm.is_some() || pr.typing_question
                    });
                    if !already_loaded_same && !editing_draft {
                        step = step.with_effect(Effect::GetDecision(DecisionGetParams {
                            run_id,
                            decision_id,
                        }));
                    } else if self.pending_open_decision_run.as_ref() == Some(&run_id) {
                        self.pending_open_decision_run = None;
                        self.screen = ScreenId::PlanReview;
                    }
                } else if self.pending_open_decision_run.as_ref() == Some(&run_id) {
                    self.pending_open_decision_run = None;
                    self.notice = Some("No open decision on this run.".into());
                }
                self.sync_desktop_pending_and_notify(step)
            }
            News::RunUpdated(run) => {
                // Live push update: preserve active screen, focus, and unsent drafts.
                let is_active = self.active_run.as_ref().is_some_and(|cur| cur.id == run.id);
                let open_dec = is_active
                    .then(|| run.decisions.iter().find(|d| d.open).map(|d| d.id.clone()))
                    .flatten();
                let run_id = run.id.clone();
                self.upsert_run(run, is_active);
                let mut step = Step::handled();
                if let Some(decision_id) = open_dec {
                    let already_loaded_same = self
                        .plan_review
                        .as_ref()
                        .is_some_and(|pr| pr.decision.id == decision_id);
                    let editing_draft = self.plan_review.as_ref().is_some_and(|pr| {
                        pr.note_draft.is_some() || pr.confirm.is_some() || pr.typing_question
                    });
                    if !already_loaded_same && !editing_draft {
                        step = step.with_effect(Effect::GetDecision(DecisionGetParams {
                            run_id,
                            decision_id,
                        }));
                    }
                }
                self.sync_desktop_pending_and_notify(step)
            }
            News::DecisionLoaded(dec) => {
                if self.active_run.as_ref().is_some_and(|r| r.id != dec.run) {
                    return Step::handled();
                }
                if self.active_run.is_none() {
                    self.active_run = self.runs.iter().find(|r| r.id == dec.run).cloned();
                }
                let auto_open = self.pending_open_decision_run.as_ref() == Some(&dec.run);
                if auto_open {
                    self.pending_open_decision_run = None;
                    self.current_route = format!("/decisions/{}", dec.id);
                    self.screen = ScreenId::PlanReview;
                }
                if let Some(pr) = self.plan_review.as_mut() {
                    if pr.decision.id == dec.id {
                        pr.refresh_preserving_draft(dec);
                        return Step::handled();
                    }
                }
                self.plan_review = Some(PlanReviewState::open(dec));
                Step::handled()
            }
            News::NoteSaved(dec) => {
                if self.active_run.as_ref().is_some_and(|r| r.id != dec.run) {
                    return Step::handled();
                }
                if let Some(pr) = self.plan_review.as_mut() {
                    pr.apply_note_saved(dec);
                } else {
                    self.plan_review = Some(PlanReviewState::open(dec));
                }
                self.notice = Some("Note saved.".into());
                Step::handled()
            }
            News::SessionSteered { interrupted, .. } => {
                self.notice = Some(if interrupted {
                    "Session interrupted.".into()
                } else {
                    "Message sent to session.".into()
                });
                Step::handled()
            }
            News::DaemonStatusLoaded(status) => {
                self.daemon_status = Some(status);
                Step::handled()
            }
            News::ProvidersLoaded(providers) => {
                self.providers = providers;
                Step::handled()
            }
            News::VoiceReceived(msg) => {
                if self.active_run.as_ref().is_some_and(|r| r.id != msg.run_id) {
                    return Step::handled();
                }
                if self.voice.len() >= MAX_VOICE_LINES {
                    self.voice.pop_front();
                }
                self.voice.push_back(msg);
                Step::handled()
            }
            News::DecisionRequested {
                run_id,
                decision_id,
            } => {
                self.pushed_open_decisions
                    .insert(decision_id.clone(), run_id.clone());
                let mut step = Step::handled();
                if self.posture == Posture::Desktop
                    && self.notified_decisions.insert(decision_id.clone())
                {
                    let wf = self
                        .runs
                        .iter()
                        .find(|r| r.id == run_id)
                        .map_or("workflow", |r| r.workflow.as_str());
                    let act = self.desktop.activate_notification(decision_id.as_str());
                    step = step.with_ask(Ask::Notify {
                        id: decision_id.to_string(),
                        title: format!("Decision waiting: {wf}"),
                        body: format!(
                            "Run {} needs your review before confirming",
                            run_id.as_str()
                        ),
                        action: Some(NotifyAction::Navigate(act.route)),
                    });
                }
                let matches_active = self.active_run.as_ref().is_some_and(|r| r.id == run_id);
                let already_loaded_same = self
                    .plan_review
                    .as_ref()
                    .is_some_and(|pr| pr.decision.id == decision_id);
                let editing_draft = self.plan_review.as_ref().is_some_and(|pr| {
                    pr.note_draft.is_some() || pr.confirm.is_some() || pr.typing_question
                });
                if matches_active && !already_loaded_same && !editing_draft {
                    step = step.with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
                }
                self.sync_desktop_pending_and_notify(step)
            }
            News::DecisionsCleared { run_id } => {
                self.pushed_open_decisions.retain(|_, r| r != &run_id);
                self.sync_desktop_pending_and_notify(Step::handled())
            }
            News::WorkflowSaved(res) => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.record_saved(&res);
                }
                self.notice = Some(format!("Saved workflow `{}` ({}).", res.name, res.revision));
                Step::handled()
            }
            News::ConfigLoaded(cfg) => {
                match cfg.scope.as_str() {
                    "person" => {
                        if !self.person_config_dirty {
                            self.person_config_source = cfg.source;
                        }
                        self.person_config_revision = cfg.revision;
                        self.person_config_loaded = true;
                    }
                    _ => {
                        if !self.project_config_dirty {
                            self.project_config_source = cfg.source;
                        }
                        self.project_config_revision = cfg.revision;
                        self.project_config_loaded = true;
                    }
                }
                Step::handled()
            }
            News::ConfigSaved { scope } => {
                match scope.as_str() {
                    "person" => self.person_config_dirty = false,
                    _ => self.project_config_dirty = false,
                }
                self.notice = Some(format!("Saved {scope} configuration."));
                Step::handled().with_effect(Effect::GetConfig { scope: Some(scope) })
            }
            News::PolicyStatusLoaded(policy) => {
                let allow_metrics = !policy.active || policy.policy.metrics_allowed;
                self.policy_status = Some(*policy);
                if self.posture != Posture::Terminal
                    && allow_metrics
                    && self.metrics_summary.is_none()
                {
                    return Step::handled()
                        .with_effect(Effect::GetMetricsSummary)
                        .with_effect(Effect::GetMetricsFlaky);
                }
                Step::handled()
            }
            News::KnowledgeSourcesLoaded(sources) => {
                self.knowledge_sources = sources;
                Step::handled()
            }
            News::MetricsSummaryLoaded(summary) => {
                self.metrics_summary = Some(summary);
                Step::handled()
            }
            News::MetricsFlakyLoaded(tests) => {
                self.metrics_flaky = tests;
                Step::handled()
            }
            News::KnowledgeSearchLoaded(hits) => {
                self.knowledge_hits = hits;
                self.knowledge_selected = 0;
                Step::handled()
            }
            News::KnowledgeDocLoaded(doc) => {
                let title = format!("Knowledge: {}:{}", doc.source_id, doc.path);
                let origin = self
                    .focused_part_id
                    .clone()
                    .unwrap_or_else(|| format!("knowledge-hit-{}", self.knowledge_selected));
                self.open_drawer(title, origin, doc.content);
                Step::handled()
            }
            News::KnowledgeSynced(res) => {
                self.notice = Some(format!("Synced {} knowledge sources.", res.synced.len()));
                Step::handled().with_effect(Effect::ListKnowledgeSources)
            }
            News::LearningProposalsLoaded(proposals) => {
                self.learning_proposals = proposals;
                Step::handled()
            }
            News::LearningProposalDismissed(updated) => {
                if let Some(slot) = self
                    .learning_proposals
                    .iter_mut()
                    .find(|p| p.proposal_id == updated.proposal_id)
                {
                    *slot = updated.clone();
                }
                self.notice = Some(format!("Dismissed proposal `{}`.", updated.proposal_id));
                Step::handled()
            }
            News::MergeQueueLoaded(mq) => {
                self.merge_queue = Some(mq);
                Step::handled()
            }
            News::InitiativesLoaded(inits) => {
                self.initiatives = inits;
                Step::handled()
            }
            News::ProjectsLoaded(projs) => {
                self.projects = projs.clone();
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.set_available_projects(&projs);
                }
                Step::handled()
            }
            News::DaemonSwitched {
                target_id,
                label,
                is_remote,
            } => {
                self.desktop.set_active_daemon(&target_id, label);
                self.desktop_is_remote = is_remote;
                self.daemon_popover_anchor = None;
                self.drawer = None;
                self.session_switcher_open = false;
                self.session_switcher_query.clear();
                self.runs.clear();
                self.workflows.clear();
                self.workflow_details.clear();
                self.active_run = None;
                self.plan_review = None;
                self.voice.clear();
                self.daemon_status = None;
                self.providers.clear();
                self.policy_status = None;
                self.metrics_summary = None;
                self.metrics_flaky.clear();
                self.knowledge_sources.clear();
                self.knowledge_hits.clear();
                self.learning_proposals.clear();
                self.merge_queue = None;
                self.initiatives.clear();
                self.projects.clear();
                self.person_config_loaded = false;
                self.project_config_loaded = false;
                self.person_config_revision = None;
                self.project_config_revision = None;
                self.notified_decisions.clear();
                self.pushed_open_decisions.clear();
                self.desktop_session_views.clear();
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.notice = Some(format!("Switched daemon target to `{target_id}`."));
                let mut step = Step::handled();
                for eff in Self::initial_effects() {
                    step = step.with_effect(eff);
                }
                step = step
                    .with_effect(Effect::GetPolicyStatus)
                    .with_effect(Effect::ListProjects)
                    .with_effect(Effect::GetMergeQueueStatus(Default::default()))
                    .with_effect(Effect::ListInitiatives)
                    .with_effect(Effect::ListKnowledgeSources)
                    .with_effect(Effect::ListLearningProposals);
                self.sync_desktop_pending_and_notify(step)
            }
            News::LocalFileOpened { summary, .. } => {
                self.notice = Some(summary);
                Step::handled()
            }
            News::Error(err) => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                if err.code == yunta_protocol::error::ErrorCode::Conflict {
                    let found = err
                        .data
                        .get("found")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from);
                    if let Some(ed) = self.workflow_editor.as_mut() {
                        ed.record_conflict(err.fix.clone(), found);
                    }
                }
                self.last_error = Some(err);
                Step::handled()
            }
        }
    }

    fn upsert_run(&mut self, run: RunView, set_active: bool) {
        self.pushed_open_decisions.retain(|dec_id, run_id| {
            if run_id != &run.id {
                return true;
            }
            run.decisions.iter().any(|d| &d.id == dec_id && d.open)
        });
        let prev_selected_id = self.selected_list_run().map(|r| r.id.clone());
        if let Some(slot) = self.runs.iter_mut().find(|r| r.id == run.id) {
            if run.revision < slot.revision {
                if set_active && self.active_run.as_ref().is_none_or(|cur| cur.id != slot.id) {
                    self.active_run = Some(slot.clone());
                }
                return;
            }
            *slot = run.clone();
        } else {
            self.runs.insert(0, run.clone());
        }
        let ordered = self.ordered_run_ids();
        if let Some(target_id) = prev_selected_id {
            if let Some(pos) = ordered.iter().position(|id| id == &target_id) {
                self.selected_run = pos;
            }
        } else if let Some(pos) = ordered.iter().position(|id| id == &run.id) {
            self.selected_run = pos;
        }
        if set_active
            && self
                .active_run
                .as_ref()
                .is_none_or(|cur| cur.id != run.id || run.revision >= cur.revision)
        {
            self.active_run = Some(run);
        }
    }

    fn handle_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if let Stroke::Chord(mods, Key::Char(ch)) = stroke {
            if (mods.command || mods.control) && !mods.alt {
                match ch.to_ascii_lowercase() {
                    'k' => {
                        self.daemon_popover_anchor = None;
                        self.session_switcher_open = !self.session_switcher_open;
                        if !self.session_switcher_open {
                            self.session_switcher_query.clear();
                            if let Some(orig) = self.focused_part_id.clone() {
                                self.restore_focus_part = Some(orig);
                            }
                        }
                        return Step::handled();
                    }
                    ',' => {
                        self.session_switcher_open = false;
                        self.daemon_popover_anchor = None;
                        return self.navigate_with_effects("/settings", true);
                    }
                    '1' => {
                        self.session_switcher_open = false;
                        self.daemon_popover_anchor = None;
                        return self.navigate_with_effects("/today", true);
                    }
                    '2' => {
                        self.session_switcher_open = false;
                        self.daemon_popover_anchor = None;
                        return self.navigate_with_effects("/work", true);
                    }
                    '3' => {
                        self.session_switcher_open = false;
                        self.daemon_popover_anchor = None;
                        return self.navigate_with_effects("/health", true);
                    }
                    '4' => {
                        self.session_switcher_open = false;
                        self.daemon_popover_anchor = None;
                        return self.navigate_with_effects("/knowledge", true);
                    }
                    'e' => {
                        self.session_switcher_open = false;
                        self.daemon_popover_anchor = None;
                        return self.navigate_with_effects("/editor", true);
                    }
                    'r' => {
                        let mut step = Step::handled()
                            .with_effect(Effect::ListRuns { all: true })
                            .with_effect(Effect::ListWorkflows)
                            .with_effect(Effect::GetDaemonStatus)
                            .with_effect(Effect::GetProviderStatus)
                            .with_effect(Effect::GetPolicyStatus);
                        if let Some(run) = self.active_run.as_ref() {
                            step = step.with_effect(Effect::GetRun {
                                run_id: run.id.clone(),
                            });
                        }
                        return step;
                    }
                    _ => {}
                }
            }
        }
        if self.session_switcher_open {
            return self.handle_session_switcher_key(stroke);
        }
        if self.daemon_popover_anchor.is_some() {
            if stroke == Stroke::Decline {
                if let Some(anchor) = self.daemon_popover_anchor.take() {
                    self.restore_focus_part = Some(anchor.as_str().to_string());
                }
                return Step::handled();
            }
            return Step::ignored();
        }
        if self.drawer.is_some() {
            if stroke == Stroke::Decline {
                self.close_drawer();
                return Step::handled();
            }
            return Step::ignored();
        }
        match self.screen {
            ScreenId::PlanReview => self.handle_plan_review_key(stroke),
            ScreenId::StartForm => self.handle_start_form_key(stroke),
            ScreenId::LiveSession => self.handle_live_session_key(stroke),
            ScreenId::Runs => self.handle_runs_key(stroke),
            ScreenId::RunMap => self.handle_run_map_key(stroke),
            ScreenId::DaemonStatus => self.handle_daemon_status_key(stroke),
            ScreenId::Today | ScreenId::Work | ScreenId::Health | ScreenId::Knowledge => {
                self.handle_workspace_nav_key(stroke)
            }
            ScreenId::Settings => self.handle_settings_key(stroke),
            ScreenId::WorkflowEditor => self.handle_editor_key(stroke),
        }
    }

    fn handle_plan_review_key(&mut self, stroke: Stroke) -> Step<Effect> {
        let Some(pr) = self.plan_review.as_mut() else {
            self.screen = ScreenId::RunMap;
            return Step::handled();
        };
        match pr.handle_key(stroke) {
            PlanAction::Handled => Step::handled(),
            PlanAction::Ignored => {
                if stroke == Stroke::Char('q')
                    && pr.note_draft.is_none()
                    && pr.confirm.is_none()
                    && !pr.typing_question
                {
                    Step::leave(Leaving::Done)
                } else {
                    Step::ignored()
                }
            }
            PlanAction::Back => {
                self.screen = ScreenId::RunMap;
                Step::handled()
            }
            PlanAction::SaveNote(params) => Step::handled().with_effect(Effect::LeaveNote(params)),
            PlanAction::Resolve(params) => {
                Step::handled().with_effect(Effect::ResolveDecision(params))
            }
        }
    }

    fn build_plan_review_screen(&self, on: &View) -> Screen {
        let (doc, legend) = match &self.plan_review {
            Some(pr) => {
                let mut doc = pr.render_doc(on.beside);
                if on.posture != Posture::Terminal {
                    if let Some(confirm) = &pr.confirm {
                        doc = doc
                            .with(NamedField::new(
                                "plan-confirm-text",
                                "Optional comment",
                                confirm.answer_text.clone(),
                                "Add note or reason before confirming",
                            ))
                            .with(ActionBar::new([
                                ActionButton::new(
                                    "plan-confirm-yes",
                                    "Confirm decision",
                                    Stroke::Enter,
                                )
                                .primary(true),
                                ActionButton::new("plan-confirm-cancel", "Cancel", Stroke::Decline),
                            ]));
                    } else if pr.note_draft.is_none() {
                        let buttons: Vec<ActionButton> = pr
                            .decision
                            .menu
                            .iter()
                            .enumerate()
                            .filter(|(_, entry)| entry.offered)
                            .map(|(idx, entry)| {
                                ActionButton::new(
                                    format!("plan-option-{idx}"),
                                    format!("{}. {}", idx + 1, entry.option),
                                    Stroke::Enter,
                                )
                                .primary(entry.recommended)
                            })
                            .collect();
                        if !buttons.is_empty() {
                            doc = doc.with(ActionBar::new(buttons));
                        }
                    }
                    if on.posture == Posture::Desktop && !pr.decision.proof_files.is_empty() {
                        let file_buttons: Vec<ActionButton> = pr
                            .decision
                            .proof_files
                            .keys()
                            .enumerate()
                            .map(|(idx, path)| {
                                ActionButton::new(
                                    format!("desktop-proof-file-{idx}"),
                                    format!("Open {path}"),
                                    Stroke::Enter,
                                )
                            })
                            .collect();
                        doc = doc.with(ActionBar::new(file_buttons));
                    }
                }
                let legend = if pr.note_draft.is_some() {
                    Legend::new()
                        .arrows("move mark")
                        .key(Stroke::Tab, "stretch")
                        .key(Stroke::Enter, "save note")
                        .key(Stroke::Decline, "cancel")
                } else if pr.typing_question {
                    Legend::new()
                        .key(Stroke::Enter, "done")
                        .key(Stroke::Decline, "cancel")
                } else if pr.confirm.is_some() {
                    Legend::new()
                        .key(Stroke::Enter, "confirm")
                        .key(Stroke::Decline, "back")
                } else {
                    let mut legend = Legend::new()
                        .key(Stroke::Tab, "place")
                        .arrows("scroll")
                        .key(Stroke::Char('p'), "proof")
                        .key(Stroke::Char('n'), "note")
                        .key(Stroke::Char('d'), "choices")
                        .key(Stroke::Char('f'), "findings");
                    if pr.is_on_questions_place() {
                        legend = legend.key(Stroke::Char('a'), "answer");
                    }
                    legend
                        .key(Stroke::Decline, "back")
                        .key(Stroke::Char('q'), "quit")
                };
                (doc, legend)
            }
            None => (
                Doc::new().with(Prose::new("No open decision loaded.")),
                Legend::new()
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            ),
        };

        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Map", "Decision"])
            .legend(legend)
    }

    fn decorate_screen(&self, mut screen: Screen, posture: Posture) -> Screen {
        let metrics_allowed = self.metrics_allowed();
        if posture == Posture::Desktop {
            if self.main_scroll > 0 {
                screen.main.sight = Sight::From(self.main_scroll);
            }
            screen = screen
                .title(self.desktop.window_title())
                .chrome(render_desktop_chrome(
                    &self.desktop,
                    &self.current_route,
                    metrics_allowed,
                ));
        } else if posture != Posture::Terminal {
            let pending_decisions = self
                .runs
                .iter()
                .filter(|r| r.decisions.iter().any(|d| d.open))
                .count();
            screen = screen.chrome(render_workspace_chrome(
                &self.current_route,
                pending_decisions,
                metrics_allowed,
            ));
        }
        if self.session_switcher_open {
            let switcher_doc = render_session_switcher_doc(
                &self.desktop,
                &self.runs,
                &self.session_switcher_query,
                metrics_allowed,
            );
            let overlay = Overlay::new("Switch session & jump", switcher_doc)
                .legend(Legend::new().key(Stroke::Decline, "close"));
            screen = screen.overlay(overlay);
        } else if let Some(anchor) = &self.daemon_popover_anchor {
            let popover_doc = render_daemon_popover_doc(
                &self.available_daemons,
                &self.desktop.active_daemon_id,
                &self.desktop.active_daemon_label,
            );
            let overlay = Overlay::popover(anchor.clone(), "Switch daemon", popover_doc)
                .legend(Legend::new().key(Stroke::Decline, "close"));
            screen = screen.overlay(overlay);
        } else if let Some(drawer) = &self.drawer {
            let drawer_doc = if drawer.title.starts_with("Read-only: ") {
                Doc::new()
                    .with(Code::whole(
                        drawer.title.trim_start_matches("Read-only: "),
                        None,
                        drawer.body.as_str(),
                    ))
                    .with(ActionBar::new([ActionButton::new(
                        "drawer-close",
                        "Close drawer",
                        Stroke::Decline,
                    )]))
            } else {
                render_evidence_drawer_doc(drawer)
            };
            let overlay = Overlay::drawer(drawer.title.clone(), drawer_doc)
                .legend(Legend::new().key(Stroke::Decline, "close"));
            screen = screen.overlay(overlay);
        } else if let Some(part) = &self.restore_focus_part {
            screen = screen.focus(Some(PartId::from(part.as_str())));
        }
        if let Some(err) = &self.last_error {
            screen = screen.noted(Noted::new(Mark::Failed, err.fix.clone()));
        } else if let Some(note) = &self.notice {
            screen = screen.noted(Noted::new(Mark::Done, note.clone()));
        }
        screen
    }
}

impl App for YuntaApp {
    type News = News;
    type Effect = Effect;

    fn update(&mut self, input: Input<Self::News>) -> Step<Self::Effect> {
        match input {
            Input::Posture(p) => {
                self.posture = p;
                if !self.bootstrapped {
                    self.bootstrapped = true;
                    let mut step = Step::handled();
                    for eff in Self::initial_effects() {
                        step = step.with_effect(eff);
                    }
                    if let Some(run_id) = self.pending_open_run.clone() {
                        step = step.with_effect(Effect::GetRun { run_id });
                    }
                    if p != Posture::Terminal {
                        step = step
                            .with_effect(Effect::GetPolicyStatus)
                            .with_effect(Effect::ListProjects)
                            .with_effect(Effect::GetMergeQueueStatus(Default::default()))
                            .with_effect(Effect::ListInitiatives)
                            .with_effect(Effect::ListKnowledgeSources)
                            .with_effect(Effect::ListLearningProposals);
                    }
                    return step;
                }
                Step::handled()
            }
            Input::Fits(_) | Input::Pulse(_) => Step::handled(),
            Input::Laid(laid) => {
                self.main_scroll = laid.main.first;
                Step::handled()
            }
            Input::Focus(part) => {
                self.focused_part_id = Some(part.as_str().to_string());
                self.restore_focus_part = None;
                Step::handled()
            }
            Input::News(news) => self.handle_news(news),
            Input::Key(stroke) => {
                self.restore_focus_part = None;
                self.handle_key(stroke)
            }
            Input::Paste(text) => {
                self.restore_focus_part = None;
                self.handle_paste(&text)
            }
            Input::Navigate(route) => {
                self.restore_focus_part = None;
                self.handle_navigate(route)
            }
            Input::Pick(part) => {
                self.restore_focus_part = None;
                self.handle_pick(part)
            }
            Input::Edit { field, value, .. } => {
                self.restore_focus_part = None;
                self.handle_edit(field, value)
            }
            Input::Select { field, value } => {
                self.restore_focus_part = None;
                self.handle_select(field, value)
            }
            Input::Canvas(part, canvas_input) => {
                self.restore_focus_part = None;
                self.handle_canvas(part, canvas_input)
            }
            Input::Closing(_) => Step::leave(Leaving::Interrupted),
            _ => Step::ignored(),
        }
    }

    fn view(&self, on: &View) -> Screen {
        let screen = match self.screen {
            ScreenId::Runs => self.build_runs_screen(on),
            ScreenId::StartForm => self.build_start_form_screen(),
            ScreenId::RunMap => self.build_run_map_screen(on),
            ScreenId::PlanReview => self.build_plan_review_screen(on),
            ScreenId::LiveSession => self.build_live_session_screen(),
            ScreenId::DaemonStatus => self.build_daemon_status_screen(),
            ScreenId::Today => self.build_today_screen(),
            ScreenId::Work => self.build_work_screen(),
            ScreenId::Health => self.build_health_screen(),
            ScreenId::Knowledge => self.build_knowledge_screen(),
            ScreenId::Settings => self.build_settings_screen(),
            ScreenId::WorkflowEditor => self.build_workflow_editor_screen(),
        };
        self.decorate_screen(screen, on.posture)
    }
}
