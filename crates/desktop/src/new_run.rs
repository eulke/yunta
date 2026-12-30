//! The New run screens this app holds, one per place, and what the rules they share with the
//! terminal cannot know: which place the person is on, whether they may start there and why not.
//!
//! [`NewRun`] holds every rule of the screen. [`NewRuns`] keeps one for each [`NewRunPlace`], so
//! what a person writes for one project, workspace or daemon never shows on another and is there
//! when they come back. A correction is a place of its own: it writes into no draft.
//!
//! A screen learns from [`DesktopStore::attend_new_run`] alone that a person came to it or left it
//! and that a list changed. It compares what the store holds with what the screen was last told,
//! so no writer of the runs, the workflows, the role or the open tab has to know the screen. The
//! alternative, a call at each of those places, misses the next one somebody adds.
//!
//! The calls themselves are `connection::new_run`'s, and the paint is `views::new_run`'s.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::time::Instant;

use yunta_domain::event::RunStatus;
use yunta_domain::id::RunId;
use yunta_domain::workspaces::Access;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Method, Refresh};
use yunta_protocol::usage::WorkflowUsageView;
use yunta_protocol::views::{
    PreflightReport, ProjectView, ProviderModelsView, RemediationAction, RunView,
    WorkflowSummaryView,
};
use yunta_render::new_run::{
    Action, Call, Focus, NewRun, Notice, Question, Reaction, Remedy, Said, Target, WayOut,
};

use crate::workspace::{
    ConnectionState, DaemonProblem, DesktopStore, EditorTab, FactorySection, OperationalState,
    StatusNotice, TabKind,
};
use crate::workspaces_model::{effective_project_access, max_effective_project_access};

/// Where a New run screen starts its run, and which earlier run it follows.
///
/// A project can appear in several workspaces of one daemon, and a daemon can serve a project
/// that is in none.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NewRunPlace {
    pub daemon: String,
    pub workspace: Option<String>,
    pub project: Option<String>,
    pub follows: Option<RunId>,
}

impl NewRunPlace {
    fn target(&self) -> Target {
        Target {
            project: self.project.clone(),
            workspace: self.workspace.clone(),
        }
    }
}

/// Whether the person can start a run from the place they are on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartAccess {
    Granted,
    /// The daemon has not said yet what this person may do.
    Connecting,
    /// Why not, and what they can do about it.
    Refused(Notice),
}

/// Every New run screen, and which one a person is on.
#[derive(Default)]
pub(crate) struct NewRuns {
    screens: BTreeMap<NewRunPlace, NewRunScreen>,
    /// The correction on screen. `None` while the screen is the one of the project selected.
    correcting: Option<NewRunPlace>,
    /// Where the screen last sent the focus, with a count that grows each time, so a window moves
    /// the focus once per ask. It lives through a daemon switch: a count that started again could
    /// equal the one a window last applied, and that window would move nothing.
    focus: Option<(u64, Focus)>,
    /// The run that last took the place of a screen, and when.
    became: Option<(RunId, Instant)>,
}

struct NewRunScreen {
    run: NewRun,
    /// The workflows the screen was last told. Telling it the same ones again asks again.
    workflows: Option<Vec<WorkflowSummaryView>>,
    /// The runs it was last told.
    runs: Vec<RunId>,
    /// The name of the project it was last told.
    project: Option<String>,
    /// Whether the project is to be read, as each visit does: its branches and its uncommitted
    /// files change outside this app.
    reads_project: bool,
    unasked: Option<Unasked>,
}

/// Why the last question of a screen has no answer coming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unasked {
    /// This person may not ask yet. The screen asks as soon as they may.
    Withheld,
    /// The daemon answered with an error. The screen asks once the daemon answers a refresh.
    Failed,
}

/// What a New run screen asks for after [`DesktopStore::attend_new_run`].
pub(crate) struct Attended {
    pub(crate) place: NewRunPlace,
    pub(crate) reactions: Vec<Reaction>,
    pub(crate) reads_project: bool,
}

impl NewRunScreen {
    fn new(run: NewRun) -> Self {
        Self {
            run,
            workflows: None,
            runs: Vec::new(),
            project: None,
            reads_project: true,
            unasked: None,
        }
    }

    /// `question` was not sent. The screen asks as soon as the person may.
    fn withhold(&mut self, question: Question) {
        self.run.check_withheld(question);
        self.unasked = Some(Unasked::Withheld);
    }

    /// Asks what is held unless it was asked. Where the workflows are known it says so through
    /// them, which leaves the text a person is in the middle of as they typed it.
    fn ask(&mut self) -> Reaction {
        match &self.workflows {
            Some(workflows) => self.run.workflows_listed(workflows.clone()),
            None => self.run.act(Action::LeaveField),
        }
    }
}

impl DesktopStore {
    /// The place the New run screen is on: the correction a person opened, else the project
    /// selected.
    #[must_use]
    pub fn new_run_place(&self) -> NewRunPlace {
        self.new_runs
            .correcting
            .clone()
            .unwrap_or_else(|| NewRunPlace {
                daemon: self.active_daemon.id.clone(),
                workspace: self.workspace_picker.selected.clone(),
                project: self.workspace_picker.project.clone(),
                follows: None,
            })
    }

    /// The New run screen of [`Self::new_run_place`], once a person came to it.
    #[must_use]
    pub fn new_run(&self) -> Option<&NewRun> {
        let place = self.new_run_place();
        self.new_runs.screens.get(&place).map(|screen| &screen.run)
    }

    /// The stopped run the New run screen corrects.
    #[must_use]
    pub fn corrected_run(&self) -> Option<&RunId> {
        self.new_runs.correcting.as_ref()?.follows.as_ref()
    }

    /// Where the screen last sent the focus, and how many times it did.
    pub(crate) fn new_run_focus(&self) -> Option<&(u64, Focus)> {
        self.new_runs.focus.as_ref()
    }

    /// Whether a window shows the New run screen.
    #[must_use]
    pub fn shows_new_run(&self) -> bool {
        self.main_window_shows_new_run()
            || (self.torn_off_tabs.values()).any(|torn| is_new_run(&torn.tab))
    }

    pub(crate) fn main_window_shows_new_run(&self) -> bool {
        self.active_session().is_some_and(|session| {
            session.active_tab().is_some_and(is_new_run)
                || session.split_right_tab.as_ref().is_some_and(is_new_run)
        })
    }

    /// Whether this person may start a run of some project of this daemon, so the app offers them
    /// the New run screen.
    #[must_use]
    pub fn can_open_new_run(&self) -> bool {
        self.maintenance_reason.is_none()
            && self.role_starts_runs()
            && (self.workspace_picker.access_checks_enabled != Some(true)
                || self.administers_projects()
                || self.workspace_picker.items.iter().any(|workspace| {
                    max_effective_project_access(workspace)
                        .is_some_and(|grant| grant >= Access::Run)
                }))
    }

    fn role_starts_runs(&self) -> bool {
        !self.is_read_only()
            && self
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::RunStart))
    }

    fn administers_projects(&self) -> bool {
        self.is_admin() && self.workspace_picker.can_manage
    }

    /// A managed workspace grants access in that workspace. Only an administrator
    /// can launch independently of it while workspace checks apply.
    pub(crate) fn standalone_projects(
        &self,
    ) -> impl Iterator<Item = &crate::workspace::ProjectEntry> {
        let standalone = self.workspace_picker.access_checks_enabled != Some(true)
            || self.administers_projects();
        self.projects.iter().filter(move |_| standalone)
    }

    /// A request without a project follows the folder the desktop connects from.
    /// The daemon can serve a different folder under the registered name `default`.
    pub(crate) fn launch_folder(&self) -> Option<&str> {
        self.new_runs
            .screens
            .get(&NewRunPlace {
                daemon: self.active_daemon.id.clone(),
                workspace: None,
                project: None,
                follows: None,
            })?
            .project
            .as_deref()
    }

    /// Typed connection or operational problem blocking a run start, if any.
    #[must_use]
    pub fn start_access_problem(&self) -> Option<&DaemonProblem> {
        match (&self.connection_state, &self.operational_state) {
            (ConnectionState::Disconnected(problem), _) | (_, OperationalState::Error(problem)) => {
                Some(problem)
            }
            _ => None,
        }
    }

    /// Whether this person can start a run from [`Self::new_run_place`]. The daemon judges the
    /// start again: this only spares a person the start it would refuse.
    #[must_use]
    pub fn start_access(&self) -> StartAccess {
        if let Some(problem) = self.start_access_problem() {
            return match problem {
                DaemonProblem::Offline(info) => refused(
                    "Daemon offline (local buffer kept usable):",
                    info.inline_text(),
                    Some(WayOut::Here(Remedy::CheckAgain)),
                ),
                DaemonProblem::Unauthenticated(info) => refused(
                    &info.problem,
                    info.fix.clone().unwrap_or_default(),
                    Some(WayOut::Here(Remedy::CheckAgain)),
                ),
                DaemonProblem::Forbidden(info) => refused(
                    &info.problem,
                    info.fix.clone().unwrap_or_default(),
                    Some(WayOut::Here(Remedy::CheckAgain)),
                ),
                DaemonProblem::Incompatible(info) => refused(
                    &info.problem,
                    info.fix.clone().unwrap_or_default(),
                    Some(WayOut::Here(Remedy::CheckAgain)),
                ),
                DaemonProblem::Maintenance(info) => refused(
                    "Daemon maintenance required.",
                    info.inline_text(),
                    Some(WayOut::Elsewhere(RemediationAction::RunMigrate)),
                ),
                DaemonProblem::RequestFailed(info) => refused(
                    &info.problem,
                    info.fix.clone().unwrap_or_default(),
                    Some(WayOut::Here(Remedy::CheckAgain)),
                ),
            };
        }
        if let Some(reason) = &self.maintenance_reason {
            return refused(
                "Daemon maintenance required.",
                format!(
                    "{reason} Open Migrations and apply blocking migrations before starting runs."
                ),
                Some(WayOut::Elsewhere(RemediationAction::RunMigrate)),
            );
        }
        if self.connected_role.is_none() && !self.is_read_only() {
            return StartAccess::Connecting;
        }
        let why = if !self.role_starts_runs() {
            Some("Read-only role: starting workflow runs is disabled.")
        } else if self.new_runs.correcting.is_some() {
            let stands = self
                .corrected_source()
                .is_some_and(|source| self.can_follow(source));
            (!stands).then_some("Check that the original ended and you can run in its workspace.")
        } else {
            self.why_not_in_project()
        };
        match why {
            Some(why) => refused(why, String::new(), None),
            None => StartAccess::Granted,
        }
    }

    /// Why the project selected takes no run of this person.
    fn why_not_in_project(&self) -> Option<&'static str> {
        let picker = &self.workspace_picker;
        if picker.selected.is_some() {
            let Some(workspace) = picker.active() else {
                return Some("This workspace is unavailable. Choose a different destination.");
            };
            let Some(project) = &picker.project else {
                return Some("Select one project to load its workflows.");
            };
            return match effective_project_access(workspace, project) {
                Some(access) if access >= Access::Run => None,
                Some(Access::Read) => Some("You have read access to this project."),
                _ => Some("You do not have run access to this project."),
            };
        }
        if let Some(name) = &picker.project {
            return (!self.standalone_projects().any(|item| &item.name == name))
                .then_some("This project is unavailable. Choose another project.");
        }
        if picker.access_checks_enabled != Some(true) || self.administers_projects() {
            return None;
        }
        // The daemon can infer a destination only for one runnable project in one workspace. A
        // shared project still needs a workspace choice.
        let runnable = picker.items.iter().flat_map(|workspace| {
            workspace.projects.iter().filter(move |project| {
                effective_project_access(workspace, project)
                    .is_some_and(|grant| grant >= Access::Run)
            })
        });
        (runnable.take(2).count() != 1)
            .then_some("Choose a workspace and a project to load its workflows.")
    }

    /// The stopped run the screen corrects, while the daemon still lists it.
    pub(crate) fn corrected_source(&self) -> Option<&RunView> {
        let id = self.corrected_run()?;
        self.runs.iter().find(|run| run.id == *id)
    }

    /// Whether this person can start a run that follows `source`: the correction of a stopped one,
    /// or what comes after one that finished. A new run needs launch access in the recorded
    /// workspace itself, even when another workspace grants control over an existing run of the
    /// same project.
    #[must_use]
    pub fn can_follow(&self, source: &RunView) -> bool {
        if !matches!(source.status, RunStatus::Stopped | RunStatus::Finished)
            || !self.can_control_run(&source.id)
            || self.active_daemon.is_preview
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

    /// The workflows the person can pick where they are, or `None` while they are not known. A
    /// correction keeps the workflow of its stopped run.
    fn workflows_on_offer(&self) -> Option<&[WorkflowSummaryView]> {
        let picker = &self.workspace_picker;
        if self.new_runs.correcting.is_some() {
            None
        } else if self.active_daemon.is_preview {
            Some(&self.workflows)
        } else if picker.selected.is_some() || picker.project.is_some() {
            picker.project.as_ref().and(picker.workflows.as_deref())
        } else {
            self.inbox.last_sync.map(|_| self.workflows.as_slice())
        }
    }

    /// Whether the workflows of the project selected were read.
    pub(crate) fn knows_workflows(&self) -> bool {
        self.workflows_on_offer().is_some()
    }

    /// The runs of the project `place` starts in, whose name is `project` when the place names
    /// none.
    fn runs_at<'a>(
        &'a self,
        place: &'a NewRunPlace,
        project: Option<&'a str>,
    ) -> impl Iterator<Item = &'a RunView> {
        let project = place.project.as_deref().or(project);
        self.runs.iter().filter(move |run| {
            let (at, workspace) = match &run.target {
                Some(target) => (Some(&target.project_id), target.workspace.as_deref()),
                None => (run.project.as_ref(), None),
            };
            project.is_some()
                && at.map(String::as_str) == project
                && (place.workspace.is_none() || place.workspace.as_deref() == workspace)
        })
    }

    /// Tells the screen on show what changed since it was last told, and the others that nobody is
    /// on them. What it returns is for the connection to send.
    pub(crate) fn attend_new_run(&mut self) -> Option<Attended> {
        let place = self.new_run_place();
        let shown = self.shows_new_run();
        for (at, screen) in &mut self.new_runs.screens {
            if screen.run.is_open() && !(shown && *at == place) {
                // best-effort: leaving asks the daemon for nothing.
                let _ = screen.run.act(Action::Leave);
            }
        }
        if !shown {
            return None;
        }
        let mut screen = match self.new_runs.screens.remove(&place) {
            Some(screen) => screen,
            None if place.follows.is_none() => NewRunScreen::new(NewRun::new(place.target())),
            None => return None,
        };
        let granted = self.start_access() == StartAccess::Granted;
        let mut reactions = Vec::new();

        let runs = || self.runs_at(&place, screen.project.as_deref());
        if !runs().map(|run| &run.id).eq(&screen.runs) {
            let runs: Vec<RunView> = runs().cloned().collect();
            screen.run.runs_listed(&runs);
            screen.runs = runs.into_iter().map(|run| run.id).collect();
        }
        if let Some(offered) = self.workflows_on_offer() {
            if screen.workflows.as_deref() != Some(offered) {
                screen.workflows = Some(offered.to_vec());
                reactions.push(screen.run.workflows_listed(offered.to_vec()));
            }
        }
        if !screen.run.is_open() {
            screen.reads_project = true;
            screen.unasked = None;
            reactions.push(screen.run.act(Action::Open));
        } else if granted && screen.unasked == Some(Unasked::Withheld) {
            screen.unasked = None;
            reactions.push(screen.ask());
        }
        let reads_project = granted && std::mem::take(&mut screen.reads_project);

        self.new_runs.screens.insert(place.clone(), screen);
        Some(Attended {
            place,
            reactions,
            reads_project,
        })
    }

    /// Takes one step of a person on the screen they are on.
    pub(crate) fn act_on_new_run(&mut self, action: Action) -> Reaction {
        let place = self.new_run_place();
        let Some(screen) = self.new_runs.screens.get_mut(&place) else {
            return Reaction::default();
        };
        if action == Action::Take(Remedy::CheckAgain) {
            screen.reads_project = true;
        }
        screen.run.act(action)
    }

    /// Sends the focus where the screen of `place` asked, when a person is on it.
    pub(crate) fn focus_new_run(&mut self, place: &NewRunPlace, focus: Focus) {
        let there = self
            .new_runs
            .screens
            .get(place)
            .is_some_and(|screen| screen.run.is_open());
        if there {
            let count = self.new_runs.focus.as_ref().map_or(0, |(count, _)| *count);
            self.new_runs.focus = Some((count.wrapping_add(1), focus));
        }
    }

    /// `question` was not sent: the person may not ask it.
    pub(crate) fn new_run_check_withheld(&mut self, place: &NewRunPlace, question: Question) {
        if let Some(screen) = self.new_runs.screens.get_mut(place) {
            screen.withhold(question);
        }
    }

    /// The daemon answered `question`, with a report or with an error.
    pub(crate) fn new_run_checked(
        &mut self,
        place: &NewRunPlace,
        question: Question,
        answer: Result<PreflightReport, ProtocolError>,
    ) -> Reaction {
        let Some(screen) = self.new_runs.screens.get_mut(place) else {
            return Reaction::default();
        };
        let starts = screen.run.is_starting();
        let reaction = match answer {
            Ok(report) => screen.run.checked(question, report),
            Err(error) => {
                screen.unasked = Some(Unasked::Failed);
                screen.run.check_failed(question, error)
            }
        };
        // A correction whose start the answer stops. A person who left reads it where they are.
        let stopped = starts && !screen.run.is_starting();
        let notice = stopped.then(|| screen.run.notice()).flatten();
        if let Some(notice) = notice.filter(|_| !screen.run.is_open()) {
            self.status_notice = Some(StatusNotice {
                message: notice.words(),
                is_error: true,
            });
        }
        reaction
    }

    /// The daemon answered the `provider.models` a screen sent with `refresh`: with `lists`, or
    /// with none it could give.
    pub(crate) fn new_run_models_listed(
        &mut self,
        place: &NewRunPlace,
        refresh: Refresh,
        lists: Option<Vec<ProviderModelsView>>,
    ) -> Reaction {
        let Some(screen) = self.new_runs.screens.get_mut(place) else {
            return Reaction::default();
        };
        match lists {
            Some(lists) => screen.run.models_listed(refresh, lists),
            None => {
                screen.run.models_unlisted(refresh);
                Reaction::default()
            }
        }
    }

    /// The daemon answered what the last runs of `workflow` used, or could not say it.
    pub(crate) fn new_run_usage_read(
        &mut self,
        place: &NewRunPlace,
        workflow: &str,
        usage: Option<WorkflowUsageView>,
    ) {
        let Some(screen) = self.new_runs.screens.get_mut(place) else {
            return;
        };
        match usage {
            Some(usage) => screen.run.usage_read(workflow, usage),
            None => screen.run.usage_unread(workflow),
        }
    }

    pub(crate) fn new_run_project_read(&mut self, place: &NewRunPlace, project: ProjectView) {
        if let Some(screen) = self.new_runs.screens.get_mut(place) {
            screen.project = Some(project.name.clone());
            screen.run.project_read(project);
        }
    }

    /// The daemon answers again. A question it answered with an error is asked again, and a
    /// project it could not say is read again.
    pub(crate) fn retry_new_run_reads(&mut self) {
        for screen in self.new_runs.screens.values_mut() {
            if screen.unasked == Some(Unasked::Failed) {
                screen.unasked = Some(Unasked::Withheld);
            }
            screen.reads_project |= screen.project.is_none();
        }
    }

    /// Something a check judges changed in another place of the app: the project's setup, its
    /// settings or the daemon's maintenance. The screen on show asks again, and no screen says any
    /// more what an earlier start failed with.
    pub(crate) fn recheck_new_runs(&mut self) {
        for (place, screen) in &mut self.new_runs.screens {
            if place.daemon != self.active_daemon.id {
                continue;
            }
            screen.reads_project = true;
            let again = screen.run.act(Action::Take(Remedy::CheckAgain));
            for call in again.send {
                match call {
                    Call::Preflight { question, .. } => screen.withhold(question),
                    Call::ListModels(params) => screen.run.models_unlisted(params.refresh),
                    Call::ReadUsage(params) => screen.run.usage_unread(&params.workflow),
                    Call::Start(_) => {}
                }
            }
        }
    }

    /// The run a screen started exists. Whether the person waited for it there, so it takes the
    /// screen's place, and what of the `warnings` of its start the screen had not said.
    pub(crate) fn new_run_started(
        &mut self,
        place: &NewRunPlace,
        warnings: Vec<String>,
    ) -> (bool, Vec<String>) {
        let Some(screen) = self.new_runs.screens.get_mut(place) else {
            return (false, warnings);
        };
        let waited = screen.run.is_open();
        let new = screen.run.not_shown(warnings);
        screen.run.started();
        if place.follows.is_some() {
            self.new_runs.screens.remove(place);
            self.new_runs.correcting.take_if(|at| at == place);
            self.new_run_place_changed();
        }
        (waited, new)
    }

    /// The daemon did not start the run of `place`. Whether the person is there to read why.
    pub(crate) fn new_run_refused(
        &mut self,
        place: &NewRunPlace,
        error: ProtocolError,
    ) -> (Reaction, bool) {
        match self.new_runs.screens.get_mut(place) {
            Some(screen) => {
                let reaction = screen.run.start_failed(error);
                (reaction, screen.run.is_open())
            }
            None => (Reaction::default(), false),
        }
    }

    /// What stops a start from the place the person is on.
    #[must_use]
    pub fn new_run_notice(&self) -> Option<Notice> {
        if let StartAccess::Refused(notice) = self.start_access() {
            return Some(notice);
        }
        self.new_run()?.notice()
    }

    /// Whether the screen on show offers to write the project's first configuration.
    pub(crate) fn new_run_needs_setup(&self) -> bool {
        self.new_run_notice().is_some_and(|notice| {
            notice
                .ways_out
                .contains(&WayOut::Elsewhere(RemediationAction::InitProject))
        })
    }

    /// Puts the screen on the correction of `source`, as the person left it when they opened it
    /// before.
    pub(crate) fn correct_run(&mut self, source: &RunId) {
        let Some(stopped) = self.runs.iter().find(|run| run.id == *source) else {
            return;
        };
        let target = stopped.target.as_ref();
        let place = NewRunPlace {
            daemon: self.active_daemon.id.clone(),
            workspace: target.and_then(|target| target.workspace.clone()),
            project: target
                .map(|target| target.project_id.clone())
                .or_else(|| stopped.project.clone()),
            follows: Some(source.clone()),
        };
        if !self.new_runs.screens.contains_key(&place) {
            // The seed differs at each call, and a stopped run can be corrected more than once.
            let key = format!(
                "correct-{source}-{:016x}",
                RandomState::new().hash_one(source)
            );
            let run = NewRun::following(place.target(), stopped, key);
            self.new_runs
                .screens
                .insert(place.clone(), NewRunScreen::new(run));
        }
        self.new_runs.correcting = Some(place);
        self.new_run_place_changed();
    }

    /// Puts the screen back on the project selected. The correction keeps what it holds.
    pub(crate) fn leave_correction(&mut self) {
        self.new_runs.correcting = None;
        self.new_run_place_changed();
    }

    /// Points what belongs to the project of [`Self::new_run_place`] at it: its settings, and
    /// what setting it up would write.
    pub(crate) fn new_run_place_changed(&mut self) {
        self.sync_config_project();
        self.init_preview = None;
        self.init_preview_loading = false;
        self.init_show_yaml = false;
    }

    /// Nobody is on any screen, and no correction is on show.
    pub(crate) fn leave_new_runs(&mut self) {
        self.new_runs.correcting = None;
        for screen in self.new_runs.screens.values_mut() {
            // best-effort: leaving asks the daemon for nothing.
            let _ = screen.run.act(Action::Leave);
        }
    }

    /// When `run` took the place of the New run screen it started from.
    pub(crate) fn became_run_at(&self, run: &RunId) -> Option<Instant> {
        let (became, at) = self.new_runs.became.as_ref()?;
        (became == run).then_some(*at)
    }

    /// Puts `run` in the place of the New run screen, in every window that shows it.
    pub(crate) fn show_run_for_new_run(&mut self, run: &RunId, now: Instant) {
        let Some(view) = self.runs.iter().find(|held| held.id == *run) else {
            return;
        };
        let tab = EditorTab::run(view);
        self.new_runs.became = Some((run.clone(), now));
        for torn in self.torn_off_tabs.values_mut() {
            if is_new_run(&torn.tab) {
                torn.tab = tab.clone();
                torn.session_id = run.to_string();
            }
        }
        let session = self.active_session_mut();
        if session.split_right_tab.as_ref().is_some_and(is_new_run) {
            session.split_right_tab = Some(tab.clone());
        }
        if session.active_tab().is_some_and(is_new_run) {
            session.close_tab(session.active_tab_index);
            self.switch_session(run.as_str());
            self.active_session_mut().open_or_focus_tab(tab);
        }
    }
}

pub(crate) fn is_new_run(tab: &EditorTab) -> bool {
    matches!(
        tab.kind,
        TabKind::FactoryView {
            section: FactorySection::NewRun
        }
    )
}

fn refused(lead: &str, text: String, way_out: Option<WayOut>) -> StartAccess {
    StartAccess::Refused(Notice {
        says: vec![Said {
            lead: lead.to_string(),
            text,
        }],
        ways_out: way_out.into_iter().collect(),
    })
}
