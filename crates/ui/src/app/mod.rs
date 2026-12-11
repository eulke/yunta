//! Host-independent [`YuntaApp`] implementing [`surco_core::App`].
//!
//! Renders all interactive screens (`Runs`, `StartForm`, `RunMap`,
//! `PlanReview`, `LiveSession`, `DaemonStatus`, `Today`, `Work`, `Health`,
//! `Knowledge`, `Settings`, `WorkflowEditor`) strictly from protocol views
//! and `yunta-render` pieces, emitting declarative [`Effect`] requests for
//! host performers.
//!
//! Its map:
//! - `runs`: Runs list with canonical visual-order selection and Start Form (workflow, gates, inputs).
//! - `run_map`: Run Map node inspection and lifecycle actions, Live Session, and Daemon Status.
//! - `workspace`: 3-layer workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, `Settings`) and Workflow Editor.

mod run_map;
mod runs;
mod workspace;

use std::collections::{BTreeMap, VecDeque};

use surco_core::components::{Legend, Prose};
use surco_core::{
    App, Doc, Input, Leaving, Mark, Noted, Posture, Region, Screen, Step, Stroke, View,
};
use yunta_domain::id::RunId;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{DecisionGetParams, PolicyStatusView};
use yunta_protocol::views::{
    DaemonStatusView, ProviderStatusView, RunView, VoiceMessage, WorkflowSourceView,
    WorkflowSummaryView,
};

use crate::editor::WorkflowEditorState;
use crate::intent::{Effect, News};
use crate::plan_review::{PlanAction, PlanReviewState};
use crate::workspace_views::{EvidenceDrawerState, SettingsScope};

pub use run_map::LiveSessionState;
pub use runs::{StartFormFocus, StartFormState};

/// Maximum ephemeral voice lines retained in memory for the live session view.
const MAX_VOICE_LINES: usize = 200;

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
    pub knowledge_sources: Vec<KnowledgeSourceSpec>,
    pub project_config_source: String,
    pub project_config_revision: Option<String>,
    pub project_config_loaded: bool,
    pub person_config_source: String,
    pub person_config_revision: Option<String>,
    pub person_config_loaded: bool,
    pub settings_editing: bool,
    pub settings_edit_line: String,
    pub work_filter: String,
    pub settings_scope: SettingsScope,
    pub workflow_editor: Option<WorkflowEditorState>,
    pub drawer: Option<EvidenceDrawerState>,
    pub focused_part_id: Option<String>,
    pub current_route: String,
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
            knowledge_sources: Vec::new(),
            project_config_source: String::new(),
            project_config_revision: None,
            project_config_loaded: false,
            person_config_source: String::new(),
            person_config_revision: None,
            person_config_loaded: false,
            settings_editing: false,
            settings_edit_line: String::new(),
            work_filter: String::new(),
            settings_scope: SettingsScope::Person,
            workflow_editor: None,
            drawer: None,
            focused_part_id: None,
            current_route: "/runs".to_string(),
            last_error: None,
            notice: None,
        }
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
        let normalized = route.trim();
        if self.current_route == normalized {
            return;
        }
        self.current_route = normalized.to_string();
        match normalized {
            "" | "/" | "/today" => self.screen = ScreenId::Today,
            "/work" => self.screen = ScreenId::Work,
            "/health" => self.screen = ScreenId::Health,
            "/knowledge" => self.screen = ScreenId::Knowledge,
            "/settings" => self.screen = ScreenId::Settings,
            "/editor" => self.screen = ScreenId::WorkflowEditor,
            "/daemon" => self.screen = ScreenId::DaemonStatus,
            _ => self.screen = ScreenId::Runs,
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
                Step::handled()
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
                if let Some(name) = target_name {
                    return Step::handled().with_effect(Effect::GetWorkflow { name });
                }
                Step::handled()
            }
            News::WorkflowLoaded(wf) => {
                self.workflow_details.insert(wf.name.clone(), wf);
                Step::handled()
            }
            News::RunLoaded(run) | News::RunStarted(run) | News::DecisionResolved(run) => {
                let same_run = self.active_run.as_ref().is_some_and(|cur| cur.id == run.id);
                if !same_run {
                    self.voice.clear();
                    self.plan_review = None;
                    self.selected_node = 0;
                    self.resume_runner_index = None;
                }
                let run_id = run.id.clone();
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
                if let Some(decision_id) = open_dec {
                    return Step::handled().with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
                }
                Step::handled()
            }
            News::RunUpdated(run) => {
                // Live push update: preserve active screen, focus, and unsent drafts.
                let is_active = self.active_run.as_ref().is_some_and(|cur| cur.id == run.id);
                let open_dec = is_active
                    .then(|| run.decisions.iter().find(|d| d.open).map(|d| d.id.clone()))
                    .flatten();
                let run_id = run.id.clone();
                self.upsert_run(run, is_active);
                if let Some(decision_id) = open_dec {
                    let already_loaded_same = self
                        .plan_review
                        .as_ref()
                        .is_some_and(|pr| pr.decision.id == decision_id);
                    let editing_draft = self.plan_review.as_ref().is_some_and(|pr| {
                        pr.note_draft.is_some() || pr.confirm.is_some() || pr.typing_question
                    });
                    if !already_loaded_same && !editing_draft {
                        return Step::handled().with_effect(Effect::GetDecision(
                            DecisionGetParams {
                                run_id,
                                decision_id,
                            },
                        ));
                    }
                }
                Step::handled()
            }
            News::DecisionLoaded(dec) => {
                if self.active_run.as_ref().is_some_and(|r| r.id != dec.run) {
                    return Step::handled();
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
                let matches_active = self.active_run.as_ref().is_some_and(|r| r.id == run_id);
                let already_loaded_same = self
                    .plan_review
                    .as_ref()
                    .is_some_and(|pr| pr.decision.id == decision_id);
                let editing_draft = self.plan_review.as_ref().is_some_and(|pr| {
                    pr.note_draft.is_some() || pr.confirm.is_some() || pr.typing_question
                });
                if !matches_active || already_loaded_same || editing_draft {
                    return Step::handled();
                }
                Step::handled().with_effect(Effect::GetDecision(DecisionGetParams {
                    run_id,
                    decision_id,
                }))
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
                        self.person_config_source = cfg.source;
                        self.person_config_revision = cfg.revision;
                        self.person_config_loaded = true;
                    }
                    _ => {
                        self.project_config_source = cfg.source;
                        self.project_config_revision = cfg.revision;
                        self.project_config_loaded = true;
                    }
                }
                Step::handled()
            }
            News::ConfigSaved { scope } => {
                self.notice = Some(format!("Saved {scope} configuration."));
                Step::handled().with_effect(Effect::GetConfig { scope: Some(scope) })
            }
            News::PolicyStatusLoaded(policy) => {
                self.policy_status = Some(*policy);
                Step::handled()
            }
            News::KnowledgeSourcesLoaded(sources) => {
                self.knowledge_sources = sources;
                Step::handled()
            }
            News::Error(err) => {
                if err.code == yunta_protocol::error::ErrorCode::Conflict {
                    if let Some(ed) = self.workflow_editor.as_mut() {
                        ed.record_conflict(err.fix.clone());
                    }
                }
                self.last_error = Some(err);
                Step::handled()
            }
        }
    }

    fn upsert_run(&mut self, run: RunView, set_active: bool) {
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
        if self.drawer.is_some() && stroke == Stroke::Decline {
            self.close_drawer();
            return Step::handled();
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
                let doc = pr.render_doc(on.beside);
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

        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Map", "Decision"])
            .legend(legend);
        self.decorate_screen(screen)
    }

    pub(super) fn decorate_screen(&self, mut screen: Screen) -> Screen {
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
                    return step;
                }
                Step::handled()
            }
            Input::Pulse(_) => Step::handled(),
            Input::News(news) => self.handle_news(news),
            Input::Key(stroke) => self.handle_key(stroke),
            Input::Closing(_) => Step::leave(Leaving::Interrupted),
            _ => Step::ignored(),
        }
    }

    fn view(&self, on: &View) -> Screen {
        match self.screen {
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
        }
    }
}
