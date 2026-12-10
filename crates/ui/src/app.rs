//! Host-independent [`YuntaApp`] implementing [`surco_core::App`].
//!
//! Renders all six interactive screens (`Runs`, `StartForm`, `RunMap`,
//! `PlanReview`, `LiveSession`, `DaemonStatus`) strictly from protocol views
//! and `yunta-render` pieces, emitting declarative [`Effect`] requests for
//! host performers.

use std::collections::{BTreeMap, VecDeque};

use surco_core::components::{Fields, Heading, Legend, Note as SurcoNote, Noted, Prose, Section};
use surco_core::{
    App, Doc, Input, Leaving, Line, Mark, Posture, Region, Screen, Side, Step, Stroke, Tone, View,
};
use yunta_domain::edit::WorkflowEdit;
use yunta_domain::id::{GateId, OptionId};
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    ConfigSaveParams, DecisionGetParams, PolicyStatusView, RunRequest, SessionMessageParams,
};
use yunta_protocol::views::{
    DaemonStatusView, ExpectedRevision, ProviderStatusView, RunView, VoiceMessage,
    WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::pieces::AtAGlance;

use crate::editor::WorkflowEditorState;
use crate::intent::{Effect, News};
use crate::plan_review::{PlanAction, PlanReviewState};
use crate::workspace_views::{
    render_health_doc, render_knowledge_doc, render_settings_doc, render_today_doc,
    render_work_doc, EvidenceDrawerState, SettingsScope,
};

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

/// Interactive state for the Start Form screen (`s`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartFormState {
    pub workflow_index: usize,
    pub request: String,
    pub selected_gates: BTreeMap<GateId, OptionId>,
    pub typing_request: bool,
}

/// Interactive state for the Live Session voice/steering screen (`v`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSessionState {
    pub draft: String,
    pub typing: bool,
}

/// Host-independent Yunta interactive application built on [`surco_core::App`].
#[derive(Debug, Clone)]
pub struct YuntaApp {
    pub screen: ScreenId,
    pub posture: Posture,
    pub runs: Vec<RunView>,
    pub selected_run: usize,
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
            runs: Vec::new(),
            selected_run: 0,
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

    fn selected_run_view(&self) -> Option<&RunView> {
        self.active_run
            .as_ref()
            .or_else(|| self.runs.get(self.selected_run))
    }

    fn handle_news(&mut self, news: News) -> Step<Effect> {
        self.last_error = None;
        match news {
            News::RunsLoaded(runs) => {
                self.runs = runs;
                if self.selected_run >= self.runs.len() && !self.runs.is_empty() {
                    self.selected_run = self.runs.len() - 1;
                }
                Step::handled()
            }
            News::WorkflowsLoaded(wfs) => {
                let first_name = wfs.first().map(|w| w.name.clone());
                self.workflows = wfs;
                if let Some(name) = first_name {
                    return Step::handled().with_effect(Effect::GetWorkflow { name });
                }
                Step::handled()
            }
            News::WorkflowLoaded(wf) => {
                self.workflow_details.insert(wf.name.clone(), wf);
                Step::handled()
            }
            News::RunLoaded(run) | News::RunStarted(run) | News::DecisionResolved(run) => {
                let open_dec = run.decisions.iter().find(|d| d.open).map(|d| d.id.clone());
                let run_id = run.id.clone();
                self.upsert_run(run);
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
            News::DecisionLoaded(dec) => {
                self.plan_review = Some(PlanReviewState::open(dec));
                Step::handled()
            }
            News::NoteSaved(dec) => {
                if let Some(pr) = self.plan_review.as_mut() {
                    pr.refresh(dec);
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
                if self.voice.len() >= MAX_VOICE_LINES {
                    self.voice.pop_front();
                }
                self.voice.push_back(msg);
                Step::handled()
            }
            News::DecisionRequested {
                run_id,
                decision_id,
            } => Step::handled().with_effect(Effect::GetDecision(DecisionGetParams {
                run_id,
                decision_id,
            })),
            News::WorkflowSaved(res) => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.record_saved(&res);
                }
                self.notice = Some(format!("Saved workflow `{}` ({}).", res.name, res.revision));
                Step::handled()
            }
            News::ConfigSaved => {
                self.notice = Some("Saved project configuration.".into());
                Step::handled()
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

    fn upsert_run(&mut self, run: RunView) {
        if let Some(slot) = self.runs.iter_mut().find(|r| r.id == run.id) {
            *slot = run.clone();
        } else {
            self.runs.insert(0, run.clone());
            self.selected_run = 0;
        }
        self.active_run = Some(run);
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

    fn handle_workspace_nav_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('1') => {
                self.navigate_to_route("/today");
                Step::handled()
            }
            Stroke::Char('2') => {
                self.navigate_to_route("/work");
                Step::handled()
            }
            Stroke::Char('3') => {
                self.navigate_to_route("/health");
                Step::handled().with_effect(Effect::GetPolicyStatus)
            }
            Stroke::Char('4') => {
                self.navigate_to_route("/knowledge");
                Step::handled()
            }
            Stroke::Char(',') => {
                self.navigate_to_route("/settings");
                Step::handled().with_effect(Effect::GetPolicyStatus)
            }
            Stroke::Char('e') => self.open_workflow_editor(),
            Stroke::Enter => {
                if self.plan_review.is_some() {
                    self.screen = ScreenId::PlanReview;
                } else {
                    self.screen = ScreenId::Runs;
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    fn handle_settings_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.navigate_to_route("/today");
                Step::handled()
            }
            Stroke::Tab => {
                self.settings_scope = self.settings_scope.next();
                Step::handled()
            }
            Stroke::Char('w') => {
                if self.settings_scope == SettingsScope::Project {
                    let source = if self.project_config_source.trim().is_empty() {
                        "version: 1\n".to_string()
                    } else {
                        self.project_config_source.clone()
                    };
                    return Step::handled().with_effect(Effect::SaveConfig(ConfigSaveParams {
                        scope: "project".into(),
                        source,
                        expected: ExpectedRevision::Absent,
                    }));
                }
                Step::handled()
            }
            Stroke::Char('r') => Step::handled().with_effect(Effect::GetPolicyStatus),
            _ => Step::ignored(),
        }
    }

    fn open_workflow_editor(&mut self) -> Step<Effect> {
        if self.workflow_editor.is_none() {
            if let Some(detail) = self.workflow_details.values().next().cloned() {
                self.workflow_editor = Some(WorkflowEditorState::open(detail));
            } else {
                self.workflow_editor = Some(WorkflowEditorState::from_source(
                    "draft",
                    "version: 1\ndescription: Draft workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step-1:\n    kind: command\n    run: test\n",
                ));
            }
        }
        self.screen = ScreenId::WorkflowEditor;
        self.current_route = "/editor".to_string();
        Step::handled()
    }

    fn handle_editor_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Tab | Stroke::Down => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.select_next_node();
                }
                Step::handled()
            }
            Stroke::Up => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.select_prev_node();
                }
                Step::handled()
            }
            Stroke::Char('a') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    let next_num = ed.node_ids.len() + 1;
                    let edit = WorkflowEdit::AddNode {
                        id: format!("step-{next_num}"),
                        kind: "command".into(),
                        detail: "test".into(),
                    };
                    if let Err(err) = ed.apply(&edit) {
                        self.notice = Some(err.to_string());
                    }
                }
                Step::handled()
            }
            Stroke::Char('c') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if ed.node_ids.len() >= 2 {
                        let from = ed
                            .node_ids
                            .get(ed.selected_node)
                            .cloned()
                            .unwrap_or_default();
                        let to = ed
                            .node_ids
                            .get((ed.selected_node + 1) % ed.node_ids.len())
                            .cloned()
                            .unwrap_or_default();
                        if from != to {
                            if let Err(err) = ed.apply(&WorkflowEdit::Connect { from, to }) {
                                self.notice = Some(err.to_string());
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('p') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.cycle_save_place();
                }
                Step::handled()
            }
            Stroke::Char('w') => {
                if let Some(ed) = self.workflow_editor.as_ref() {
                    return Step::handled()
                        .with_effect(Effect::SaveWorkflow(ed.save_params(false)));
                }
                Step::handled()
            }
            Stroke::Char('W') => {
                if let Some(ed) = self.workflow_editor.as_ref() {
                    return Step::handled().with_effect(Effect::SaveWorkflow(ed.save_params(true)));
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    fn handle_runs_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Down | Stroke::Char('j') => {
                if self.selected_run + 1 < self.runs.len() {
                    self.selected_run += 1;
                }
                Step::handled()
            }
            Stroke::Up | Stroke::Char('k') => {
                self.selected_run = self.selected_run.saturating_sub(1);
                Step::handled()
            }
            Stroke::Enter => {
                if let Some(run) = self.runs.get(self.selected_run).cloned() {
                    let id = run.id.clone();
                    self.active_run = Some(run);
                    self.screen = ScreenId::RunMap;
                    return Step::handled().with_effect(Effect::GetRun { run_id: id });
                }
                Step::handled()
            }
            Stroke::Char('s') => {
                self.screen = ScreenId::StartForm;
                self.start_form.typing_request = false;
                if let Some(wf) = self.workflows.get(self.start_form.workflow_index) {
                    return Step::handled().with_effect(Effect::GetWorkflow {
                        name: wf.name.clone(),
                    });
                }
                Step::handled().with_effect(Effect::ListWorkflows)
            }
            Stroke::Char('h') => {
                self.screen = ScreenId::DaemonStatus;
                Step::handled()
                    .with_effect(Effect::GetDaemonStatus)
                    .with_effect(Effect::GetProviderStatus)
            }
            Stroke::Char('e') => self.open_workflow_editor(),
            Stroke::Char('t') => {
                self.navigate_to_route("/today");
                Step::handled()
            }
            Stroke::Char('r') => Step::handled().with_effect(Effect::ListRuns { all: true }),
            _ => Step::ignored(),
        }
    }

    fn handle_start_form_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if self.start_form.typing_request {
            return match stroke {
                Stroke::Decline => {
                    self.start_form.typing_request = false;
                    Step::handled()
                }
                Stroke::Backspace => {
                    self.start_form.request.pop();
                    Step::handled()
                }
                Stroke::Enter => {
                    self.start_form.typing_request = false;
                    self.submit_start_form()
                }
                Stroke::Char(c) => {
                    self.start_form.request.push(c);
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        match stroke {
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Up | Stroke::Char('k') => {
                self.start_form.workflow_index = self.start_form.workflow_index.saturating_sub(1);
                if let Some(wf) = self.workflows.get(self.start_form.workflow_index) {
                    return Step::handled().with_effect(Effect::GetWorkflow {
                        name: wf.name.clone(),
                    });
                }
                Step::handled()
            }
            Stroke::Down | Stroke::Char('j') => {
                if self.start_form.workflow_index + 1 < self.workflows.len() {
                    self.start_form.workflow_index += 1;
                }
                if let Some(wf) = self.workflows.get(self.start_form.workflow_index) {
                    return Step::handled().with_effect(Effect::GetWorkflow {
                        name: wf.name.clone(),
                    });
                }
                Step::handled()
            }
            Stroke::Char('i') => {
                self.start_form.typing_request = true;
                Step::handled()
            }
            Stroke::Enter => self.submit_start_form(),
            _ => Step::ignored(),
        }
    }

    fn submit_start_form(&self) -> Step<Effect> {
        let Some(wf) = self.workflows.get(self.start_form.workflow_index) else {
            return Step::handled();
        };
        let req = RunRequest {
            workflow: wf.name.clone(),
            request: (!self.start_form.request.trim().is_empty())
                .then(|| self.start_form.request.clone()),
            gates: self.start_form.selected_gates.clone(),
            ..Default::default()
        };
        Step::handled().with_effect(Effect::StartRun(req))
    }

    fn handle_run_map_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Char('d') => {
                if self.plan_review.is_some() {
                    self.screen = ScreenId::PlanReview;
                    return Step::handled();
                }
                let target = self.selected_run_view().and_then(|run| {
                    run.decisions
                        .iter()
                        .find(|d| d.open)
                        .map(|d| (run.id.clone(), d.id.clone()))
                });
                if let Some((run_id, decision_id)) = target {
                    self.screen = ScreenId::PlanReview;
                    return Step::handled().with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
                }
                Step::handled()
            }
            Stroke::Char('v') => {
                self.screen = ScreenId::LiveSession;
                Step::handled()
            }
            Stroke::Char('x') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::StopRun {
                        run_id: run.id.clone(),
                    });
                }
                Step::handled()
            }
            Stroke::Char('r') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::GetRun {
                        run_id: run.id.clone(),
                    });
                }
                Step::handled()
            }
            _ => Step::ignored(),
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
                if stroke == Stroke::Char('q') && pr.note_draft.is_none() && pr.confirm.is_none() {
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

    fn handle_live_session_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if self.live_session.typing {
            return match stroke {
                Stroke::Decline => {
                    self.live_session.typing = false;
                    Step::handled()
                }
                Stroke::Backspace => {
                    self.live_session.draft.pop();
                    Step::handled()
                }
                Stroke::Char(c) => {
                    self.live_session.draft.push(c);
                    Step::handled()
                }
                Stroke::Enter => {
                    self.live_session.typing = false;
                    let msg = self.live_session.draft.trim().to_string();
                    self.live_session.draft.clear();
                    if msg.is_empty() {
                        return Step::handled();
                    }
                    if let Some(run) = self.selected_run_view() {
                        return Step::handled().with_effect(Effect::SteerSession(
                            SessionMessageParams {
                                run_id: run.id.clone(),
                                session_id: None,
                                message: Some(msg),
                            },
                        ));
                    }
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        match stroke {
            Stroke::Decline => {
                self.screen = ScreenId::RunMap;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Char('m') => {
                self.live_session.typing = true;
                Step::handled()
            }
            Stroke::Char('!') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::InterruptSession(
                        SessionMessageParams {
                            run_id: run.id.clone(),
                            session_id: None,
                            message: Some("interrupt".into()),
                        },
                    ));
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    fn handle_daemon_status_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Char('r') => Step::handled()
                .with_effect(Effect::GetDaemonStatus)
                .with_effect(Effect::GetProviderStatus),
            _ => Step::ignored(),
        }
    }

    fn build_runs_screen(&self, on: &View) -> Screen {
        let doc = yunta_render::views::render_run_list(&self.runs);
        let mut screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs"])
            .legend(
                Legend::new()
                    .arrows("select")
                    .key(Stroke::Enter, "open")
                    .key(Stroke::Char('s'), "start")
                    .key(Stroke::Char('h'), "daemon")
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Char('q'), "quit"),
            );
        if on.beside {
            if let Some(run) = self.runs.get(self.selected_run) {
                let glance = AtAGlance {
                    facts: vec![
                        ("workflow", run.workflow.clone()),
                        ("base", run.base_sha.clone()),
                        ("tokens", format!("{} weighted", run.usage.weighted_tokens)),
                    ],
                    acts: None,
                };
                screen = screen.side(Side::right(Region::new(Doc::new().with(glance))));
            }
        }
        self.decorate_screen(screen)
    }

    fn build_start_form_screen(&self) -> Screen {
        let mut doc = Doc::new().with(Heading::new("Start a run"));
        if self.workflows.is_empty() {
            doc = doc.with(Prose::new("No workflows loaded."));
        } else {
            let mut sec = Section::new(Line::new().push(Tone::Strong, "Workflows"));
            for (idx, wf) in self.workflows.iter().enumerate() {
                let prefix = if idx == self.start_form.workflow_index {
                    "> "
                } else {
                    "  "
                };
                sec = sec.with(SurcoNote::new(format!(
                    "{prefix}{} - {}",
                    wf.name, wf.description
                )));
            }
            doc = doc.with(sec);
            if let Some(wf) = self.workflows.get(self.start_form.workflow_index) {
                if let Some(detail) = self.workflow_details.get(&wf.name) {
                    doc.extend(yunta_render::views::render_workflow_show(detail));
                }
            }
        }
        let req_display = if self.start_form.typing_request {
            format!("{}_", self.start_form.request)
        } else if self.start_form.request.is_empty() {
            "(press i to enter request)".to_string()
        } else {
            self.start_form.request.clone()
        };
        doc = doc.with(Fields::new().push_if("request", req_display));

        let legend = if self.start_form.typing_request {
            Legend::new()
                .key(Stroke::Enter, "start")
                .key(Stroke::Decline, "done typing")
        } else {
            Legend::new()
                .arrows("workflow")
                .key(Stroke::Char('i'), "edit request")
                .key(Stroke::Enter, "start")
                .key(Stroke::Decline, "back")
                .key(Stroke::Char('q'), "quit")
        };

        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Start"])
            .legend(legend);
        self.decorate_screen(screen)
    }

    fn build_run_map_screen(&self) -> Screen {
        let doc = match self.selected_run_view() {
            Some(run) => yunta_render::views::render_run_status(run),
            None => Doc::new().with(Prose::new("No run selected.")),
        };
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Map"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('d'), "decision")
                    .key(Stroke::Char('v'), "session")
                    .key(Stroke::Char('x'), "stop")
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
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
                } else if pr.confirm.is_some() {
                    Legend::new()
                        .key(Stroke::Enter, "confirm")
                        .key(Stroke::Decline, "back")
                } else {
                    Legend::new()
                        .key(Stroke::Tab, "place")
                        .arrows("scroll")
                        .key(Stroke::Char('p'), "proof")
                        .key(Stroke::Char('n'), "note")
                        .key(Stroke::Char('d'), "choices")
                        .key(Stroke::Char('f'), "findings")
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

    fn build_live_session_screen(&self) -> Screen {
        let mut doc = Doc::new().with(Heading::new("Live session"));
        if self.voice.is_empty() {
            doc = doc.with(Prose::new("Waiting for session voice and tool activity."));
        } else {
            let mut sec = Section::new(Line::new().push(Tone::Strong, "Activity"));
            for msg in &self.voice {
                sec = sec.with(SurcoNote::new(format!(
                    "[{}] ({}) {}",
                    msg.kind,
                    msg.session_id.as_str(),
                    msg.text
                )));
            }
            doc = doc.with(sec);
        }
        let draft_view = if self.live_session.typing {
            format!("{}_", self.live_session.draft)
        } else {
            "(press m to send message)".to_string()
        };
        doc = doc.with(Fields::new().push_if("say", draft_view));

        let legend = if self.live_session.typing {
            Legend::new()
                .key(Stroke::Enter, "send")
                .key(Stroke::Decline, "cancel")
        } else {
            Legend::new()
                .key(Stroke::Char('m'), "message")
                .key(Stroke::Char('!'), "interrupt")
                .key(Stroke::Decline, "back")
                .key(Stroke::Char('q'), "quit")
        };

        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Map", "Session"])
            .legend(legend);
        self.decorate_screen(screen)
    }

    fn build_daemon_status_screen(&self) -> Screen {
        let mut doc = match &self.daemon_status {
            Some(status) => yunta_render::views::render_daemon_status(status),
            None => Doc::new().with(Prose::new("Loading daemon status.")),
        };
        if !self.providers.is_empty() {
            doc.extend(yunta_render::views::render_provider_list(&self.providers));
        }
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Daemon"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn build_today_screen(&self) -> Screen {
        let doc = render_today_doc(&self.runs);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Today"])
            .legend(
                Legend::new()
                    .key(Stroke::Enter, "open")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn build_work_screen(&self) -> Screen {
        let doc = render_work_doc(&self.runs, &self.work_filter);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Work"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn build_health_screen(&self) -> Screen {
        let doc = render_health_doc(self.policy_status.as_ref(), &self.runs);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Health"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn build_knowledge_screen(&self) -> Screen {
        let doc = render_knowledge_doc(self.policy_status.as_ref(), &self.knowledge_sources);
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Knowledge"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn build_settings_screen(&self) -> Screen {
        let doc = render_settings_doc(
            self.settings_scope,
            &self.project_config_source,
            self.policy_status.as_ref(),
        );
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Settings", self.settings_scope.label()])
            .legend(
                Legend::new()
                    .key(Stroke::Tab, "scope")
                    .key(Stroke::Char('w'), "save")
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn build_workflow_editor_screen(&self) -> Screen {
        let doc = match &self.workflow_editor {
            Some(ed) => ed.render_doc(),
            None => Doc::new().with(Prose::new("No workflow loaded in editor.")),
        };
        let screen = Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Workflows", "Editor"])
            .legend(
                Legend::new()
                    .key(Stroke::Tab, "node")
                    .key(Stroke::Char('a'), "add")
                    .key(Stroke::Char('c'), "connect")
                    .key(Stroke::Char('p'), "place")
                    .key(Stroke::Char('w'), "save")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            );
        self.decorate_screen(screen)
    }

    fn decorate_screen(&self, mut screen: Screen) -> Screen {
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
            ScreenId::RunMap => self.build_run_map_screen(),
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
