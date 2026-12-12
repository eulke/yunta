//! Workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, `Settings`),
//! interactive pointer/form/route/canvas handlers, and `WorkflowEditor` screen.

use surco_core::canvas::CanvasInput;
use surco_core::components::{Legend, Prose};
use surco_core::{Ask, Doc, Leaving, PartId, Region, Route, Screen, Step, Stroke};
use yunta_domain::edit::WorkflowEdit;
use yunta_domain::id::RunId;
use yunta_domain::learning::LearningProposalStatus;
use yunta_protocol::methods::{
    ConfigSaveParams, DecisionGetParams, KnowledgeGetParams, KnowledgeSearchParams,
    KnowledgeSyncParams, LearningDismissParams, MergeQueueStatusParams,
};
use yunta_protocol::views::ExpectedRevision;

use super::{ScreenId, YuntaApp};
use crate::desktop_state::switcher_session_targets;
use crate::editor::{default_detail_for_kind, WorkflowEditorState};
use crate::intent::Effect;
use crate::plan_review::PlanAction;
use crate::router::{parse_app_route, AppRoute};
use crate::text_edit::{pop_last_grapheme, push_pasted_line};
use crate::workspace_views::{
    filter_work_runs, render_health_doc, render_knowledge_doc, render_settings_doc,
    render_today_doc, render_work_doc, SettingsScope, MAX_TODAY_DECISIONS,
};

impl YuntaApp {
    pub(super) fn handle_paste(&mut self, text: &str) -> Step<Effect> {
        if self.session_switcher_open {
            push_pasted_line(&mut self.session_switcher_query, text);
            return Step::handled();
        }
        if self.screen == ScreenId::Settings && self.settings_editing {
            push_pasted_line(&mut self.settings_edit_line, text);
            return Step::handled();
        }
        if self.screen == ScreenId::LiveSession && self.live_session.typing {
            push_pasted_line(&mut self.live_session.draft, text);
            return Step::handled();
        }
        if self.screen == ScreenId::StartForm {
            if self.start_form.typing_request {
                push_pasted_line(&mut self.start_form.request, text);
                return Step::handled();
            }
            if let Some(key) = self.start_form.typing_input.clone() {
                push_pasted_line(self.start_form.inputs.entry(key).or_default(), text);
                return Step::handled();
            }
        }
        if self.screen == ScreenId::PlanReview {
            if let Some(pr) = self.plan_review.as_mut() {
                if pr.paste_active_input(text) {
                    return Step::handled();
                }
            }
        }
        Step::ignored()
    }

    pub(super) fn handle_navigate(&mut self, route: Route) -> Step<Effect> {
        self.session_switcher_open = false;
        self.session_switcher_query.clear();
        self.daemon_popover_anchor = None;
        self.drawer = None;
        let parsed = parse_app_route(&route.path);
        match parsed {
            AppRoute::Run(ref raw_id) => {
                if let Ok(run_id) = RunId::parse(raw_id) {
                    self.current_route = format!("/runs/{run_id}");
                    self.screen = ScreenId::RunMap;
                    self.pending_open_run = Some(run_id.clone());
                    return Step::handled().with_effect(Effect::GetRun { run_id });
                }
                self.pending_open_run = None;
                self.navigate_with_effects("/runs", false)
            }
            AppRoute::Decision(ref target_dec_id) => {
                self.pending_open_run = None;
                self.current_route = parsed.canonical_path();
                if let Some((run_id, decision_id)) =
                    self.find_open_decision(target_dec_id.as_deref())
                {
                    let mut step = Step::handled();
                    if let Some(run) = self.runs.iter().find(|r| r.id == run_id).cloned() {
                        self.active_run = Some(run);
                    } else {
                        if self.active_run.as_ref().is_some_and(|r| r.id != run_id) {
                            self.active_run = None;
                        }
                        step = step.with_effect(Effect::ListRuns { all: true });
                    }
                    if self
                        .plan_review
                        .as_ref()
                        .is_some_and(|pr| pr.decision.id != decision_id)
                    {
                        self.plan_review = None;
                    }
                    self.screen = ScreenId::PlanReview;
                    return step.with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
                }
                self.screen = ScreenId::Today;
                Step::handled().with_effect(Effect::ListRuns { all: true })
            }
            _ => self.navigate_with_effects(&route.path, false),
        }
    }

    pub(super) fn navigate_with_effects(&mut self, route: &str, emit_ask: bool) -> Step<Effect> {
        self.session_switcher_open = false;
        self.session_switcher_query.clear();
        self.daemon_popover_anchor = None;
        self.drawer = None;
        self.pending_open_run = None;
        let parsed = parse_app_route(route);
        let normalized = parsed.canonical_path();
        let route_changed = self.current_route != normalized;
        let mut step = Step::handled();
        if emit_ask && route_changed {
            step = step.with_ask(Ask::Navigate(Route::push(normalized.clone())));
        }
        self.current_route = normalized;
        match parsed {
            AppRoute::Today => {
                self.screen = ScreenId::Today;
                step.with_effect(Effect::ListRuns { all: true })
                    .with_effect(Effect::GetPolicyStatus)
            }
            AppRoute::Work { filter } => {
                if let Some(f) = filter {
                    self.work_filter = f;
                }
                self.screen = ScreenId::Work;
                step.with_effect(Effect::ListRuns { all: true })
                    .with_effect(Effect::GetMergeQueueStatus(
                        MergeQueueStatusParams::default(),
                    ))
                    .with_effect(Effect::ListInitiatives)
            }
            AppRoute::Health => {
                self.screen = ScreenId::Health;
                let mut next = step.with_effect(Effect::GetPolicyStatus);
                if self
                    .policy_status
                    .as_ref()
                    .is_some_and(|p| !p.active || p.policy.metrics_allowed)
                {
                    next = next
                        .with_effect(Effect::GetMetricsSummary)
                        .with_effect(Effect::GetMetricsFlaky);
                }
                next
            }
            AppRoute::Knowledge { query } => {
                if let Some(q) = query {
                    self.knowledge_query = q;
                }
                self.screen = ScreenId::Knowledge;
                step.with_effect(Effect::GetPolicyStatus)
                    .with_effect(Effect::ListKnowledgeSources)
                    .with_effect(Effect::ListLearningProposals)
            }
            AppRoute::Settings { scope } => {
                if let Some(s) = scope {
                    self.settings_scope = s;
                }
                self.screen = ScreenId::Settings;
                step.with_effect(Effect::GetPolicyStatus)
                    .with_effect(Effect::GetConfig {
                        scope: Some("project".into()),
                    })
                    .with_effect(Effect::GetConfig {
                        scope: Some("person".into()),
                    })
            }
            AppRoute::Editor => {
                let mut ed_step = self.open_workflow_editor();
                if emit_ask && route_changed {
                    ed_step = ed_step.with_ask(Ask::Navigate(Route::push("/editor")));
                }
                ed_step
                    .with_effect(Effect::ListProjects)
                    .with_effect(Effect::ListWorkflows)
            }
            AppRoute::Daemon => {
                self.screen = ScreenId::DaemonStatus;
                step.with_effect(Effect::GetDaemonStatus)
                    .with_effect(Effect::GetProviderStatus)
            }
            AppRoute::Run(ref raw_id) => {
                if let Ok(run_id) = RunId::parse(raw_id) {
                    self.screen = ScreenId::RunMap;
                    self.pending_open_run = Some(run_id.clone());
                    return step.with_effect(Effect::GetRun { run_id });
                }
                self.screen = ScreenId::Runs;
                step.with_effect(Effect::ListRuns { all: true })
            }
            AppRoute::Decision(_) | AppRoute::Runs => {
                self.screen = ScreenId::Runs;
                step.with_effect(Effect::ListRuns { all: true })
            }
        }
    }

    pub(super) fn handle_pick(&mut self, part: PartId) -> Step<Effect> {
        let full_id = part.as_str().to_string();
        let leaf = part_leaf(&part);
        if !matches!(
            leaf,
            "drawer-close"
                | "desktop-switcher-close"
                | "desktop-daemon-close"
                | "desktop-open-switcher"
                | "desktop-daemon-anchor"
        ) {
            self.focused_part_id = Some(full_id.clone());
        }
        match leaf {
            "desktop-open-switcher" => {
                self.daemon_popover_anchor = None;
                self.session_switcher_open = !self.session_switcher_open;
                if !self.session_switcher_open {
                    self.session_switcher_query.clear();
                }
                Step::handled()
            }
            "desktop-switcher-close" => {
                self.session_switcher_open = false;
                self.session_switcher_query.clear();
                if let Some(orig) = self.focused_part_id.clone() {
                    self.restore_focus_part = Some(orig);
                }
                Step::handled()
            }
            "desktop-pending-decisions" => self.navigate_with_effects("/today", true),
            "desktop-daemon-anchor" => {
                self.session_switcher_open = false;
                if self.daemon_popover_anchor.is_some() {
                    self.daemon_popover_anchor = None;
                } else {
                    self.daemon_popover_anchor = Some(part);
                }
                Step::handled()
            }
            "desktop-daemon-close" => {
                if let Some(anchor) = self.daemon_popover_anchor.take() {
                    self.restore_focus_part = Some(anchor.as_str().to_string());
                }
                Step::handled()
            }
            "nav-today" => self.navigate_with_effects("/today", true),
            "nav-work" => self.navigate_with_effects("/work", true),
            "nav-health" => self.navigate_with_effects("/health", true),
            "nav-knowledge" => self.navigate_with_effects("/knowledge", true),
            "nav-editor" => self.navigate_with_effects("/editor", true),
            "nav-settings" => self.navigate_with_effects("/settings", true),
            "drawer-close" => {
                self.close_drawer();
                Step::handled()
            }
            "plan-confirm-yes" => {
                let Some(pr) = self.plan_review.as_mut() else {
                    return Step::handled();
                };
                match pr.confirm_decision() {
                    PlanAction::Resolve(params) => {
                        Step::handled().with_effect(Effect::ResolveDecision(params))
                    }
                    PlanAction::SaveNote(params) => {
                        Step::handled().with_effect(Effect::LeaveNote(params))
                    }
                    PlanAction::Back => {
                        self.screen = ScreenId::RunMap;
                        Step::handled()
                    }
                    PlanAction::Handled | PlanAction::Ignored => Step::handled(),
                }
            }
            "plan-confirm-cancel" => {
                if let Some(pr) = self.plan_review.as_mut() {
                    pr.cancel_confirm();
                }
                Step::handled()
            }
            "today-open-decision" => self.open_selected_today_decision(),
            "today-inspect-evidence" => {
                self.inspect_selected_today_evidence(full_id);
                Step::handled()
            }
            "knowledge-search-go" => self.trigger_knowledge_search(),
            "knowledge-sync" => {
                Step::handled().with_effect(Effect::SyncKnowledge(KnowledgeSyncParams {
                    source_id: None,
                }))
            }
            "settings-scope-person" => {
                self.settings_scope = SettingsScope::Person;
                self.settings_editing = false;
                if !self.person_config_loaded {
                    Step::handled().with_effect(Effect::GetConfig {
                        scope: Some("person".into()),
                    })
                } else {
                    Step::handled()
                }
            }
            "settings-scope-project" => {
                self.settings_scope = SettingsScope::Project;
                self.settings_editing = false;
                if !self.project_config_loaded {
                    Step::handled().with_effect(Effect::GetConfig {
                        scope: Some("project".into()),
                    })
                } else {
                    Step::handled()
                }
            }
            "settings-scope-org" => {
                self.settings_scope = SettingsScope::Organization;
                self.settings_editing = false;
                Step::handled().with_effect(Effect::GetPolicyStatus)
            }
            "settings-save" => self.handle_settings_key(Stroke::Char('w')),
            "settings-refresh" => self.handle_settings_key(Stroke::Char('r')),
            "editor-save" => self.handle_editor_key(Stroke::Char('w')),
            "editor-force-save" => self.handle_editor_key(Stroke::Char('W')),
            "editor-add-node" => self.handle_editor_key(Stroke::Char('a')),
            "editor-remove-node" => self.handle_editor_key(Stroke::Char('x')),
            "editor-connect" => self.handle_editor_key(Stroke::Char('c')),
            "editor-disconnect" => self.handle_editor_key(Stroke::Char('d')),
            "editor-rename-apply" => self.handle_editor_key(Stroke::Char('R')),
            "editor-set-key" => self.handle_editor_key(Stroke::Char('k')),
            "editor-remove-key" => self.handle_editor_key(Stroke::Char('K')),
            "editor-add-option" => self.handle_editor_key(Stroke::Char('o')),
            "editor-remove-option" => self.handle_editor_key(Stroke::Char('O')),
            "editor-move-option" => self.handle_editor_key(Stroke::Char('m')),
            "editor-set-route" => self.handle_editor_key(Stroke::Char('t')),
            "editor-remove-route" => self.handle_editor_key(Stroke::Char('T')),
            _ => {
                if let Some(idx_s) = leaf.strip_prefix("desktop-session-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        let targets = switcher_session_targets(
                            &self.desktop,
                            &self.runs,
                            &self.session_switcher_query,
                        );
                        if let Some(target_id) = targets.get(idx).cloned() {
                            return self.switch_desktop_session(&target_id);
                        }
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("desktop-daemon-pick-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(opt) = self.available_daemons.get(idx).cloned() {
                            self.daemon_popover_anchor = None;
                            return Step::handled()
                                .with_effect(Effect::SwitchDaemon { target_id: opt.id });
                        }
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("desktop-proof-file-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        let path = self
                            .plan_review
                            .as_ref()
                            .and_then(|pr| pr.decision.proof_files.keys().nth(idx).cloned());
                        if let Some(p) = path {
                            let resolved = if !self.desktop_is_remote && !p.starts_with('/') {
                                self.selected_run_view()
                                    .and_then(|r| r.trees.first())
                                    .map(|t| format!("{}/{p}", t.path.trim_end_matches('/')))
                                    .unwrap_or(p)
                            } else {
                                p
                            };
                            return self.trigger_desktop_file_handoff(&resolved, None, full_id);
                        }
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("desktop-tree-file-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        let path = self
                            .selected_run_view()
                            .and_then(|r| r.trees.get(idx).map(|t| t.path.clone()));
                        if let Some(p) = path {
                            return self.trigger_desktop_file_handoff(&p, None, full_id);
                        }
                    }
                }
                if let Some(cohort) = leaf.strip_prefix("health-cohort-") {
                    self.work_filter = cohort.to_string();
                    self.work_selected = 0;
                    return self.navigate_with_effects("/work", true);
                }
                if let Some(idx_s) = leaf.strip_prefix("place-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(pr) = self.plan_review.as_mut() {
                            pr.select_place(idx);
                            return Step::handled();
                        }
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("plan-option-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(pr) = self.plan_review.as_mut() {
                            pr.pick_decision_option(idx);
                            return Step::handled();
                        }
                    }
                }
                if let Some(rest) = leaf.strip_prefix("run-") {
                    if let Some((g_s, e_s)) = rest.split_once('-') {
                        if let (Ok(g_idx), Ok(e_idx)) = (g_s.parse::<usize>(), e_s.parse::<usize>())
                        {
                            let run_opt = yunta_render::views::grouped_runs(&self.runs)
                                .get(g_idx)
                                .and_then(|grp| grp.get(e_idx))
                                .copied()
                                .cloned();
                            if let Some(run) = run_opt {
                                let run_id = run.id.clone();
                                if let Some(pos) =
                                    self.ordered_run_ids().iter().position(|id| id == &run_id)
                                {
                                    self.selected_run = pos;
                                }
                                self.active_run = Some(run);
                                self.screen = ScreenId::RunMap;
                                self.current_route = format!("/runs/{run_id}");
                                self.pending_open_run = Some(run_id.clone());
                                return Step::handled()
                                    .with_ask(Ask::Navigate(Route::push(
                                        self.current_route.clone(),
                                    )))
                                    .with_effect(Effect::GetRun { run_id });
                            }
                        }
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("today-decision-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        self.today_selected = idx;
                        return self.open_selected_today_decision();
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("work-run-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        self.work_selected = idx;
                        return self.open_selected_work_run();
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("knowledge-hit-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        self.knowledge_selected = idx;
                        self.focused_part_id = Some(full_id);
                        return self.open_selected_knowledge_hit();
                    }
                }
                if let Some(idx_s) = leaf.strip_prefix("learning-dismiss-") {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(prop) = self.learning_proposals.get(idx) {
                            return Step::handled().with_effect(Effect::DismissLearningProposal(
                                LearningDismissParams {
                                    proposal_id: prop.proposal_id.clone(),
                                    cooldown_ms: None,
                                },
                            ));
                        }
                    }
                }
                Step::ignored()
            }
        }
    }

    pub(super) fn handle_edit(&mut self, field: PartId, value: String) -> Step<Effect> {
        match part_leaf(&field) {
            "desktop-switcher-query" => {
                self.session_switcher_query = value;
                Step::handled()
            }
            "work-filter" => {
                self.work_filter = value;
                self.work_selected = 0;
                Step::handled()
            }
            "knowledge-search" => {
                self.knowledge_query = value;
                Step::handled()
            }
            "settings-yaml" => {
                match self.settings_scope {
                    SettingsScope::Person => {
                        self.person_config_source = value;
                        self.person_config_dirty = true;
                    }
                    SettingsScope::Project => {
                        self.project_config_source = value;
                        self.project_config_dirty = true;
                    }
                    SettingsScope::Organization => {}
                }
                Step::handled()
            }
            "plan-confirm-text" => {
                if let Some(confirm) = self.plan_review.as_mut().and_then(|pr| pr.confirm.as_mut())
                {
                    confirm.answer_text = value;
                }
                Step::handled()
            }
            "editor-failure-key" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.failure_key_draft = value;
                }
                Step::handled()
            }
            "editor-yaml" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.set_raw_source(value);
                }
                Step::handled()
            }
            "editor-rename-input" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.rename_draft = value;
                }
                Step::handled()
            }
            "editor-key-name" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.key_name_draft = value;
                }
                Step::handled()
            }
            "editor-key-value" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.key_value_draft = value;
                }
                Step::handled()
            }
            "editor-opt-id" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.option_id_draft = value;
                }
                Step::handled()
            }
            "editor-opt-label" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.option_label_draft = value;
                }
                Step::handled()
            }
            "editor-route-target" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.route_target_draft = value;
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn handle_select(&mut self, field: PartId, value: String) -> Step<Effect> {
        match part_leaf(&field) {
            "editor-workflow" => {
                if let Some(detail) = self.workflow_details.get(&value).cloned() {
                    let mut ed = WorkflowEditorState::open(detail);
                    ed.set_available_projects(&self.projects);
                    ed.set_available_workflows(&self.workflows);
                    self.workflow_editor = Some(ed);
                    self.pending_editor_workflow = None;
                    return Step::handled();
                }
                self.pending_editor_workflow = Some(value.clone());
                Step::handled().with_effect(Effect::GetWorkflow { name: value })
            }
            "editor-place" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.select_save_place_value(&value);
                }
                Step::handled()
            }
            "editor-node-kind" => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    ed.new_node_kind = value;
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn handle_canvas(&mut self, _part: PartId, input: CanvasInput) -> Step<Effect> {
        if let Some(ed) = self.workflow_editor.as_mut() {
            match ed.handle_canvas_input(input) {
                Ok(Some(msg)) => self.notice = Some(msg),
                Ok(None) => {}
                Err(err) => self.notice = Some(err.to_string()),
            }
            return Step::handled();
        }
        Step::ignored()
    }

    pub(super) fn handle_workspace_nav_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => {
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('1') => self.navigate_with_effects("/today", true),
            Stroke::Char('2') => self.navigate_with_effects("/work", true),
            Stroke::Char('3') => self.navigate_with_effects("/health", true),
            Stroke::Char('4') => self.navigate_with_effects("/knowledge", true),
            Stroke::Char(',') => self.navigate_with_effects("/settings", true),
            Stroke::Char('e') => self.navigate_with_effects("/editor", true),
            Stroke::Down => {
                match self.screen {
                    ScreenId::Today => {
                        let count = self.today_waiting_runs().len().min(MAX_TODAY_DECISIONS);
                        if count > 0 {
                            self.today_selected = (self.today_selected + 1) % count;
                        }
                    }
                    ScreenId::Work => {
                        let count = self.filtered_work_runs().len();
                        if count > 0 {
                            self.work_selected = (self.work_selected + 1) % count;
                        }
                    }
                    ScreenId::Knowledge if !self.knowledge_hits.is_empty() => {
                        self.knowledge_selected =
                            (self.knowledge_selected + 1) % self.knowledge_hits.len();
                    }
                    _ => {}
                }
                Step::handled()
            }
            Stroke::Up => {
                match self.screen {
                    ScreenId::Today => {
                        let count = self.today_waiting_runs().len().min(MAX_TODAY_DECISIONS);
                        if count > 0 {
                            self.today_selected = if self.today_selected == 0 {
                                count - 1
                            } else {
                                self.today_selected - 1
                            };
                        }
                    }
                    ScreenId::Work => {
                        let count = self.filtered_work_runs().len();
                        if count > 0 {
                            self.work_selected = if self.work_selected == 0 {
                                count - 1
                            } else {
                                self.work_selected - 1
                            };
                        }
                    }
                    ScreenId::Knowledge => {
                        let count = self.knowledge_hits.len();
                        if count > 0 {
                            self.knowledge_selected = if self.knowledge_selected == 0 {
                                count - 1
                            } else {
                                self.knowledge_selected - 1
                            };
                        }
                    }
                    _ => {}
                }
                Step::handled()
            }
            Stroke::Char('i') if self.screen == ScreenId::Today => {
                let origin = self
                    .focused_part_id
                    .clone()
                    .unwrap_or_else(|| format!("today-decision-{}", self.today_selected));
                self.inspect_selected_today_evidence(origin);
                Step::handled()
            }
            Stroke::Char('s') if self.screen == ScreenId::Knowledge => {
                Step::handled().with_effect(Effect::SyncKnowledge(KnowledgeSyncParams {
                    source_id: None,
                }))
            }
            Stroke::Char('d') if self.screen == ScreenId::Knowledge => {
                if let Some(prop) = self
                    .learning_proposals
                    .iter()
                    .find(|p| p.status == LearningProposalStatus::DraftPrOpen)
                {
                    return Step::handled().with_effect(Effect::DismissLearningProposal(
                        LearningDismissParams {
                            proposal_id: prop.proposal_id.clone(),
                            cooldown_ms: None,
                        },
                    ));
                }
                Step::handled()
            }
            Stroke::Enter => match self.screen {
                ScreenId::Today => self.open_selected_today_decision(),
                ScreenId::Work => self.open_selected_work_run(),
                ScreenId::Knowledge => {
                    if !self.knowledge_hits.is_empty() {
                        self.open_selected_knowledge_hit()
                    } else {
                        self.trigger_knowledge_search()
                    }
                }
                _ => {
                    if self.plan_review.is_some() {
                        self.screen = ScreenId::PlanReview;
                    } else {
                        self.screen = ScreenId::Runs;
                    }
                    Step::handled()
                }
            },
            _ => Step::ignored(),
        }
    }

    pub(super) fn handle_settings_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if self.settings_editing {
            return match stroke {
                Stroke::Decline => {
                    self.settings_editing = false;
                    self.settings_edit_line.clear();
                    Step::handled()
                }
                Stroke::Backspace => {
                    pop_last_grapheme(&mut self.settings_edit_line);
                    Step::handled()
                }
                Stroke::Char(c) => {
                    self.settings_edit_line.push(c);
                    Step::handled()
                }
                Stroke::Enter => {
                    let line = std::mem::take(&mut self.settings_edit_line);
                    self.settings_editing = false;
                    if !line.trim().is_empty() {
                        let (target, dirty) = match self.settings_scope {
                            SettingsScope::Person => (
                                &mut self.person_config_source,
                                &mut self.person_config_dirty,
                            ),
                            _ => (
                                &mut self.project_config_source,
                                &mut self.project_config_dirty,
                            ),
                        };
                        if !target.is_empty() && !target.ends_with('\n') {
                            target.push('\n');
                        }
                        target.push_str(&line);
                        target.push('\n');
                        *dirty = true;
                    }
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        match stroke {
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Decline => self.navigate_with_effects("/today", true),
            Stroke::Tab => {
                self.settings_scope = self.settings_scope.next();
                match self.settings_scope {
                    SettingsScope::Project if !self.project_config_loaded => Step::handled()
                        .with_effect(Effect::GetConfig {
                            scope: Some("project".into()),
                        }),
                    SettingsScope::Person if !self.person_config_loaded => Step::handled()
                        .with_effect(Effect::GetConfig {
                            scope: Some("person".into()),
                        }),
                    SettingsScope::Organization => {
                        Step::handled().with_effect(Effect::GetPolicyStatus)
                    }
                    _ => Step::handled(),
                }
            }
            Stroke::Char('i') => match self.settings_scope {
                SettingsScope::Project => {
                    if !self.project_config_loaded {
                        self.notice = Some("Loading project configuration before editing.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("project".into()),
                        });
                    }
                    self.settings_editing = true;
                    self.settings_edit_line.clear();
                    Step::handled()
                }
                SettingsScope::Person => {
                    if !self.person_config_loaded {
                        self.notice = Some("Loading person configuration before editing.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("person".into()),
                        });
                    }
                    self.settings_editing = true;
                    self.settings_edit_line.clear();
                    Step::handled()
                }
                SettingsScope::Organization => Step::handled(),
            },
            Stroke::Char('w') => match self.settings_scope {
                SettingsScope::Project => {
                    if !self.project_config_loaded {
                        self.notice = Some("Loading project configuration before saving.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("project".into()),
                        });
                    }
                    let expected = match &self.project_config_revision {
                        Some(sha256) => ExpectedRevision::Revision {
                            sha256: sha256.clone(),
                        },
                        None => ExpectedRevision::Absent,
                    };
                    let source = if self.project_config_source.trim().is_empty()
                        && self.project_config_revision.is_none()
                    {
                        "version: 1\n".to_string()
                    } else {
                        self.project_config_source.clone()
                    };
                    Step::handled().with_effect(Effect::SaveConfig(ConfigSaveParams {
                        scope: "project".into(),
                        source,
                        expected,
                    }))
                }
                SettingsScope::Person => {
                    if !self.person_config_loaded {
                        self.notice = Some("Loading person configuration before saving.".into());
                        return Step::handled().with_effect(Effect::GetConfig {
                            scope: Some("person".into()),
                        });
                    }
                    let expected = match &self.person_config_revision {
                        Some(sha256) => ExpectedRevision::Revision {
                            sha256: sha256.clone(),
                        },
                        None => ExpectedRevision::Absent,
                    };
                    let source = if self.person_config_source.trim().is_empty()
                        && self.person_config_revision.is_none()
                    {
                        "version: 1\n".to_string()
                    } else {
                        self.person_config_source.clone()
                    };
                    Step::handled().with_effect(Effect::SaveConfig(ConfigSaveParams {
                        scope: "person".into(),
                        source,
                        expected,
                    }))
                }
                SettingsScope::Organization => Step::handled(),
            },
            Stroke::Char('r') => {
                let scope_eff = match self.settings_scope {
                    SettingsScope::Person => {
                        self.person_config_dirty = false;
                        Effect::GetConfig {
                            scope: Some("person".into()),
                        }
                    }
                    SettingsScope::Project => {
                        self.project_config_dirty = false;
                        Effect::GetConfig {
                            scope: Some("project".into()),
                        }
                    }
                    SettingsScope::Organization => Effect::GetPolicyStatus,
                };
                Step::handled()
                    .with_effect(Effect::GetPolicyStatus)
                    .with_effect(scope_eff)
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn open_workflow_editor(&mut self) -> Step<Effect> {
        if self.workflow_editor.is_none() {
            let mut ed = if let Some(detail) = self.workflow_details.values().next().cloned() {
                WorkflowEditorState::open(detail)
            } else {
                WorkflowEditorState::from_source(
                    "draft",
                    "version: 1\ndescription: Draft workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step-1:\n    kind: command\n    run: test\n",
                )
            };
            if !self.projects.is_empty() {
                ed.set_available_projects(&self.projects);
            }
            if !self.workflows.is_empty() {
                ed.set_available_workflows(&self.workflows);
            }
            self.workflow_editor = Some(ed);
        } else if let Some(ed) = self.workflow_editor.as_mut() {
            if !self.projects.is_empty() {
                ed.set_available_projects(&self.projects);
            }
            if !self.workflows.is_empty() {
                ed.set_available_workflows(&self.workflows);
            }
        }
        self.screen = ScreenId::WorkflowEditor;
        self.current_route = "/editor".to_string();
        Step::handled()
    }

    pub(super) fn handle_editor_key(&mut self, stroke: Stroke) -> Step<Effect> {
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
                    let id = ed.next_unique_node_id();
                    let kind = ed.new_node_kind.clone();
                    let detail = default_detail_for_kind(&kind).to_string();
                    if let Err(err) = ed.apply(&WorkflowEdit::AddNode { id, kind, detail }) {
                        self.notice = Some(err.to_string());
                    }
                }
                Step::handled()
            }
            Stroke::Char('x') | Stroke::Delete => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if let Some(id) = ed.selected_node_id().map(str::to_string) {
                        if let Err(err) = ed.apply(&WorkflowEdit::RemoveNode { id }) {
                            self.notice = Some(err.to_string());
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('R') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if let Some(from) = ed.selected_node_id().map(str::to_string) {
                        let to = ed.rename_draft.trim().to_string();
                        if !to.is_empty() && to != from {
                            if let Err(err) = ed.apply(&WorkflowEdit::RenameNode { from, to }) {
                                self.notice = Some(err.to_string());
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('k') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    let key = ed.key_name_draft.trim().to_string();
                    let value = ed.key_value_draft.trim().to_string();
                    if !key.is_empty() {
                        let node = ed.selected_node_id().map(str::to_string);
                        if let Err(err) = ed.apply(&WorkflowEdit::SetKey { node, key, value }) {
                            self.notice = Some(err.to_string());
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('K') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    let key = ed.key_name_draft.trim().to_string();
                    if !key.is_empty() {
                        let node = ed.selected_node_id().map(str::to_string);
                        if let Err(err) = ed.apply(&WorkflowEdit::RemoveKey { node, key }) {
                            self.notice = Some(err.to_string());
                        }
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
            Stroke::Char('d') => {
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
                            if let Err(err) = ed.apply(&WorkflowEdit::Disconnect { from, to }) {
                                self.notice = Some(err.to_string());
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('o') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if ed.selected_node_kind() == Some("gate") {
                        if let Some(gate) = ed.selected_node_id().map(str::to_string) {
                            let id = if ed.option_id_draft.trim().is_empty() {
                                format!("opt-{}", ed.selected_gate_option_ids().len() + 1)
                            } else {
                                ed.option_id_draft.trim().to_string()
                            };
                            let label = if ed.option_label_draft.trim().is_empty() {
                                id.clone()
                            } else {
                                ed.option_label_draft.trim().to_string()
                            };
                            let to = (!ed.route_target_draft.trim().is_empty())
                                .then(|| ed.route_target_draft.trim().to_string());
                            if let Err(err) = ed.apply(&WorkflowEdit::AddOption {
                                gate,
                                id,
                                label,
                                to,
                                max: None,
                            }) {
                                self.notice = Some(err.to_string());
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('O') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if ed.selected_node_kind() == Some("gate") {
                        if let Some(gate) = ed.selected_node_id().map(str::to_string) {
                            let opt_id = if !ed.option_id_draft.trim().is_empty()
                                && ed
                                    .selected_gate_option_ids()
                                    .iter()
                                    .any(|o| o == ed.option_id_draft.trim())
                            {
                                Some(ed.option_id_draft.trim().to_string())
                            } else {
                                ed.selected_gate_option_ids().last().cloned()
                            };
                            if let Some(id) = opt_id {
                                if let Err(err) = ed.apply(&WorkflowEdit::RemoveOption { gate, id })
                                {
                                    self.notice = Some(err.to_string());
                                }
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('m') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if ed.selected_node_kind() == Some("gate") {
                        if let Some(gate) = ed.selected_node_id().map(str::to_string) {
                            let draft = ed.option_id_draft.trim();
                            let opt_id = if !draft.is_empty()
                                && ed.selected_gate_option_ids().iter().any(|o| o == draft)
                            {
                                Some(draft.to_string())
                            } else {
                                ed.selected_gate_option_ids().last().cloned()
                            };
                            if let Some(id) = opt_id {
                                if let Err(err) =
                                    ed.apply(&WorkflowEdit::MoveOption { gate, id, index: 0 })
                                {
                                    self.notice = Some(err.to_string());
                                }
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('t') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if let Some(node) = ed.selected_node_id().map(str::to_string) {
                        let to = ed.route_target_draft.trim().to_string();
                        if !to.is_empty() {
                            let opt_or_fail = if ed.selected_node_kind() == Some("gate") {
                                let draft = ed.option_id_draft.trim();
                                if !draft.is_empty()
                                    && ed.selected_gate_option_ids().iter().any(|o| o == draft)
                                {
                                    draft.to_string()
                                } else {
                                    ed.selected_gate_option_ids()
                                        .first()
                                        .cloned()
                                        .unwrap_or_else(|| draft.to_string())
                                }
                            } else {
                                let key = ed.failure_key_draft.trim();
                                if key.is_empty() {
                                    "failed".to_string()
                                } else {
                                    key.to_string()
                                }
                            };
                            if !opt_or_fail.is_empty() {
                                if let Err(err) = ed.apply(&WorkflowEdit::SetRoute {
                                    node,
                                    option_or_failure: opt_or_fail,
                                    to,
                                }) {
                                    self.notice = Some(err.to_string());
                                }
                            }
                        }
                    }
                }
                Step::handled()
            }
            Stroke::Char('T') => {
                if let Some(ed) = self.workflow_editor.as_mut() {
                    if let Some(node) = ed.selected_node_id().map(str::to_string) {
                        let opt_or_fail = if ed.selected_node_kind() == Some("gate") {
                            let draft = ed.option_id_draft.trim();
                            if !draft.is_empty()
                                && ed.selected_gate_option_ids().iter().any(|o| o == draft)
                            {
                                draft.to_string()
                            } else {
                                ed.selected_gate_option_ids()
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| draft.to_string())
                            }
                        } else {
                            let key = ed.failure_key_draft.trim();
                            if key.is_empty() {
                                "failed".to_string()
                            } else {
                                key.to_string()
                            }
                        };
                        if !opt_or_fail.is_empty() {
                            if let Err(err) = ed.apply(&WorkflowEdit::RemoveRoute {
                                node,
                                option_or_failure: opt_or_fail,
                            }) {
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

    pub(super) fn build_today_screen(&self) -> Screen {
        let doc = render_today_doc(&self.runs, self.today_selected);
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Today"])
            .legend(
                Legend::new()
                    .key(Stroke::Enter, "open")
                    .key(Stroke::Char('i'), "inspect")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('q'), "quit"),
            )
    }

    pub(super) fn build_work_screen(&self) -> Screen {
        let doc = render_work_doc(
            &self.runs,
            &self.work_filter,
            self.work_selected,
            self.merge_queue.as_ref(),
            &self.initiatives,
        );
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Work"])
            .legend(
                Legend::new()
                    .key(Stroke::Enter, "open")
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('e'), "editor")
                    .key(Stroke::Char('q'), "quit"),
            )
    }

    pub(super) fn build_health_screen(&self) -> Screen {
        let doc = render_health_doc(
            self.policy_status.as_ref(),
            &self.runs,
            self.metrics_summary.as_ref(),
            &self.metrics_flaky,
        );
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Health"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('4'), "knowledge")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('q'), "quit"),
            )
    }

    pub(super) fn build_knowledge_screen(&self) -> Screen {
        let doc = render_knowledge_doc(
            self.policy_status.as_ref(),
            &self.knowledge_sources,
            &self.knowledge_query,
            &self.knowledge_hits,
            &self.learning_proposals,
            self.knowledge_selected,
        );
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Knowledge"])
            .legend(
                Legend::new()
                    .key(Stroke::Enter, "search")
                    .key(Stroke::Char('s'), "sync")
                    .key(Stroke::Char('d'), "dismiss")
                    .key(Stroke::Char('1'), "today")
                    .key(Stroke::Char('2'), "work")
                    .key(Stroke::Char('3'), "health")
                    .key(Stroke::Char(','), "settings")
                    .key(Stroke::Char('q'), "quit"),
            )
    }

    pub(super) fn build_settings_screen(&self) -> Screen {
        let (source, revision, loaded) = match self.settings_scope {
            SettingsScope::Person => (
                self.person_config_source.as_str(),
                self.person_config_revision.as_deref(),
                self.person_config_loaded,
            ),
            _ => (
                self.project_config_source.as_str(),
                self.project_config_revision.as_deref(),
                self.project_config_loaded,
            ),
        };
        let editing_line = self
            .settings_editing
            .then_some(self.settings_edit_line.as_str());
        let doc = render_settings_doc(
            self.settings_scope,
            source,
            revision,
            loaded,
            editing_line,
            self.policy_status.as_ref(),
        );
        let legend = if self.settings_editing {
            Legend::new()
                .key(Stroke::Enter, "apply")
                .key(Stroke::Decline, "cancel")
        } else {
            Legend::new()
                .key(Stroke::Tab, "scope")
                .key(Stroke::Char('i'), "edit")
                .key(Stroke::Char('w'), "save")
                .key(Stroke::Char('r'), "refresh")
                .key(Stroke::Decline, "back")
                .key(Stroke::Char('q'), "quit")
        };
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Settings", self.settings_scope.label()])
            .legend(legend)
    }

    pub(super) fn build_workflow_editor_screen(&self) -> Screen {
        let doc = match &self.workflow_editor {
            Some(ed) => ed.render_doc(),
            None => Doc::new().with(Prose::new("No workflow loaded in editor.")),
        };
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Workflows", "Editor"])
            .legend(
                Legend::new()
                    .key(Stroke::Tab, "node")
                    .key(Stroke::Char('a'), "add")
                    .key(Stroke::Char('x'), "remove")
                    .key(Stroke::Char('c'), "connect")
                    .key(Stroke::Char('d'), "disconnect")
                    .key(Stroke::Char('p'), "place")
                    .key(Stroke::Char('w'), "save")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            )
    }

    fn today_waiting_runs(&self) -> Vec<&yunta_protocol::views::RunView> {
        self.runs
            .iter()
            .filter(|r| r.decisions.iter().any(|d| d.open))
            .collect()
    }

    fn filtered_work_runs(&self) -> Vec<&yunta_protocol::views::RunView> {
        filter_work_runs(&self.runs, &self.work_filter)
    }

    fn find_open_decision(
        &self,
        specific_id: Option<&str>,
    ) -> Option<(RunId, yunta_domain::id::DecisionId)> {
        for run in &self.runs {
            for dec in &run.decisions {
                if !dec.open {
                    continue;
                }
                if specific_id.is_none_or(|id| dec.id.as_str() == id) {
                    return Some((run.id.clone(), dec.id.clone()));
                }
            }
        }
        for (dec_id, run_id) in &self.pushed_open_decisions {
            if specific_id.is_none_or(|id| dec_id.as_str() == id) {
                return Some((run_id.clone(), dec_id.clone()));
            }
        }
        None
    }

    fn open_selected_today_decision(&mut self) -> Step<Effect> {
        let waiting = self.today_waiting_runs();
        if waiting.is_empty() {
            if self.plan_review.is_some() {
                self.screen = ScreenId::PlanReview;
            } else {
                self.screen = ScreenId::Runs;
            }
            return Step::handled();
        }
        let idx = self
            .today_selected
            .min(waiting.len().min(MAX_TODAY_DECISIONS).saturating_sub(1));
        if let Some(run) = waiting.get(idx).copied() {
            if let Some(dec) = run.decisions.iter().find(|d| d.open) {
                let run_id = run.id.clone();
                let decision_id = dec.id.clone();
                self.active_run = Some(run.clone());
                self.screen = ScreenId::PlanReview;
                self.current_route = format!("/decisions/{decision_id}");
                return Step::handled()
                    .with_ask(Ask::Navigate(Route::push(self.current_route.clone())))
                    .with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
            }
        }
        Step::handled()
    }

    fn inspect_selected_today_evidence(&mut self, origin_part_id: String) {
        let waiting = self.today_waiting_runs();
        let idx = self
            .today_selected
            .min(waiting.len().min(MAX_TODAY_DECISIONS).saturating_sub(1));
        if let Some(run) = waiting.get(idx).copied() {
            let dec_line = run
                .decisions
                .iter()
                .find(|d| d.open)
                .map(|d| format!("Decision {} on node {}", d.id, d.node))
                .unwrap_or_else(|| "Pending decision".to_string());
            let body = format!(
                "Run: {} ({})\nBranch: {}\nBase: {}\nHead: {}\n{}",
                run.id,
                run.workflow,
                run.branch.as_deref().unwrap_or("none"),
                run.base_sha,
                run.head_commit,
                dec_line
            );
            self.open_drawer(format!("Evidence - {}", run.workflow), origin_part_id, body);
        } else {
            self.open_drawer(
                "Evidence",
                origin_part_id,
                "No waiting decision is selected.",
            );
        }
    }

    fn open_selected_work_run(&mut self) -> Step<Effect> {
        let filtered = self.filtered_work_runs();
        let idx = self.work_selected.min(filtered.len().saturating_sub(1));
        if let Some(run) = filtered.get(idx).copied() {
            let run_id = run.id.clone();
            self.active_run = Some(run.clone());
            self.screen = ScreenId::RunMap;
            self.current_route = format!("/runs/{run_id}");
            self.pending_open_run = Some(run_id.clone());
            return Step::handled()
                .with_ask(Ask::Navigate(Route::push(self.current_route.clone())))
                .with_effect(Effect::GetRun { run_id });
        }
        Step::handled()
    }

    fn trigger_knowledge_search(&self) -> Step<Effect> {
        let query = self.knowledge_query.trim().to_string();
        if query.is_empty() {
            return Step::handled().with_effect(Effect::ListKnowledgeSources);
        }
        Step::handled().with_effect(Effect::SearchKnowledge(KnowledgeSearchParams {
            query,
            ..Default::default()
        }))
    }

    fn open_selected_knowledge_hit(&self) -> Step<Effect> {
        let idx = self
            .knowledge_selected
            .min(self.knowledge_hits.len().saturating_sub(1));
        if let Some(hit) = self.knowledge_hits.get(idx) {
            return Step::handled().with_effect(Effect::GetKnowledge(KnowledgeGetParams {
                source_id: hit.source_id.clone(),
                path: hit.path.clone(),
                start_line: Some(1),
                max_lines: Some(200),
                project_id: None,
                actor_groups: Vec::new(),
            }));
        }
        Step::handled()
    }
}

fn part_leaf(part: &PartId) -> &str {
    part.as_str().rsplit('/').next().unwrap_or(part.as_str())
}
