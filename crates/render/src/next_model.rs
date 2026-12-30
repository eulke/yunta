//! The model a stopped run goes on with: what the screen of a run, or of a decision about a
//! failed session, holds while a person picks one. No I/O, no clock and no painting.
//!
//! It is the way out of a run that cannot go on with the model it has. The run keeps what is
//! done, and the pick reaches every session its role has yet to open. The screen says so with
//! `From this step on, in this run.` Only a reviewer that must differ from others of its role
//! is picked for alone.
//!
//! A screen makes one [`NextModel`] when a run or a decision says `stopped_on`, and calls it in
//! this order:
//!
//! 1. [`NextModel::shown`] when the way on comes on screen, and sends the `provider.models` it
//!    gives. The answers go to [`NextModel::models_listed`] and [`NextModel::models_unlisted`],
//!    and what `provider.status` said, when the screen has it, to [`NextModel::providers_read`].
//!    [`NextModel::goes_on_with`] is the model to show on the control that opens the picker.
//! 2. [`NextModel::open`] when the person opens the picker, [`NextModel::view`] to paint it,
//!    [`NextModel::act`] for each thing they do and [`NextModel::close`] when they are done.
//! 3. [`NextModel::pick`] is what `run.resume` or a `retry` of `decision.resolve` carries.
//!
//! It starts on a model that can run, so a person whose account ran out goes on with one press:
//! the one that stopped while nothing says it cannot, else the first one a provider offers that
//! no provider refused in this run.
//! `yunta_testkit::model_picker` is the script every screen runs.

use std::collections::BTreeMap;

use yunta_domain::config::{provider_name, AgentProfileIcon, KnownCli};
use yunta_domain::event::StopReason;
use yunta_domain::id::{AgentName, ProviderId, Timestamp};
use yunta_domain::model::ModelPick;
use yunta_protocol::methods::Refresh;
use yunta_protocol::views::{ProviderModelsView, ProviderStatusView, RunView, StoppedSessionView};

use crate::model_picker::{
    words_of_stops, ModelChoice, ModelLists, ModelRef, ModelsView, Offer, OpenPicker,
    OtherReviewer, PickerAction, Provider, Starts, Taken, CHOOSE_A_MODEL,
};

/// How far the pick reaches.
const FROM_HERE_ON: &str = "From this step on, in this run.";
/// The same, when the pick is for one of the reviewers its role gives the step.
const FOR_THIS_REVIEWER: &str = "For this reviewer, in this run.";
/// The tag of the model the session stopped with.
const WAS_IN_USE: &str = "Was in use";
const PICK_ONE: &str = "Pick a model to go on with.";

/// What the button says that goes on from a stopped run with the model it had: `Retry` where its
/// step failed or its provider reached a limit, and `Resume` where the stop cut the work.
#[must_use]
pub fn same_model_button(run: &RunView) -> &'static str {
    let step = run.stopped_on.as_ref().map(|stopped| &stopped.step);
    let mut nodes = run.route.nodes.iter();
    let visit = nodes.find(|node| Some(&node.path) == step);
    let visit = visit.map(|node| node.visits);
    let failed = run.failures.iter().any(|failure| {
        Some(&failure.node) == step && visit.is_none_or(|visit| visit == failure.visit)
    });
    let limited = matches!(run.stop_reason, Some(StopReason::ProviderLimit { .. }));
    if failed || limited {
        "Retry"
    } else {
        "Resume"
    }
}

/// The control that opens the picker, as it reads while the picker is closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPill {
    /// The role the retry picks for, even when the last session ran a fallback.
    pub role: AgentName,
    pub icon: Option<AgentProfileIcon>,
    /// `GPT 6.2 Sol · Medium`, or [`CHOOSE_A_MODEL`] while nothing says one that can run.
    pub label: String,
    /// The provider of that model, to read after the label where a screen draws no mark.
    pub provider: Option<String>,
    /// The CLI of the mark before the label. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// What a reader who sees no mark is told: `Model: GPT 6.2 Sol, Medium effort, Codex`.
    pub spoken: String,
}

/// The model picker of one stopped session.
#[derive(Debug, Clone)]
pub struct NextModel {
    stopped: StoppedSessionView,
    lists: ModelLists,
    /// Why no session starts on a provider, in a few words.
    stops: BTreeMap<ProviderId, String>,
    /// The model the person settled on.
    picked: Option<ModelChoice>,
    /// While the picker is open.
    picker: Option<OpenPicker>,
}

impl NextModel {
    #[must_use]
    pub fn new(stopped: StoppedSessionView) -> Self {
        Self {
            stopped,
            lists: ModelLists::default(),
            stops: BTreeMap::new(),
            picked: None,
            picker: None,
        }
    }

    /// The session it is about, to tell whether the run has stopped on another since.
    #[must_use]
    pub const fn stopped_on(&self) -> &StoppedSessionView {
        &self.stopped
    }

    /// The way on comes on screen, which has to know who ran out of quota to say a model that can
    /// run. Gives the `provider.models` to send.
    #[must_use]
    pub fn shown(&mut self) -> Option<Refresh> {
        self.lists.opened()
    }

    /// Opens the picker. Gives the `provider.models` to send.
    #[must_use]
    pub fn open(&mut self) -> Option<Refresh> {
        // The effort of a proposal is its model's, which nobody asked for.
        let settled = self.picked.as_ref().and_then(|own| own.effort.clone());
        self.picker = Some(OpenPicker::at(settled.or_else(|| self.effort_in_use())));
        self.lists.opened()
    }

    /// Takes a step inside the picker, which does nothing while it is closed. Gives the
    /// `provider.models` to send.
    #[must_use]
    pub fn act(&mut self, action: PickerAction) -> Option<Refresh> {
        match action {
            PickerAction::Search(text) => self.picker.as_mut()?.search(text),
            PickerAction::FoldOlder(provider) => self.picker.as_mut()?.fold_older(&provider),
            PickerAction::LookForNew => {
                self.picker.as_ref()?;
                return self.lists.look_for_new();
            }
            action => {
                // Where a step lands does not depend on how long ago a list came.
                let taken = self
                    .picker
                    .as_ref()?
                    .taken(action, &self.offer(Timestamp(0)))?;
                self.take(&taken);
            }
        }
        None
    }

    /// Closes the picker, which settles on the model it shows.
    pub fn close(&mut self) {
        if self.picker.take().is_some() {
            self.picked = self.goes_on_with();
        }
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.picker.is_some()
    }

    /// The lists that answer the `provider.models` sent with `refresh`. Gives the next one to
    /// send.
    #[must_use]
    pub fn models_listed(
        &mut self,
        refresh: Refresh,
        lists: Vec<ProviderModelsView>,
    ) -> Option<Refresh> {
        self.lists.listed(refresh, lists)
    }

    /// The `provider.models` sent with `refresh` got an error. The picker keeps what it has.
    pub fn models_unlisted(&mut self, refresh: Refresh) {
        self.lists.unanswered(refresh);
    }

    pub const fn connection_dropped(&mut self) {
        self.lists.connection_dropped();
    }

    /// Whether the first answer is on its way. Until it lands nothing says who ran out of quota,
    /// so the model that stopped may be one that cannot run.
    #[must_use]
    pub const fn waits_for_its_lists(&self) -> bool {
        self.lists.waits_for_the_first()
    }

    /// What `provider.status` says of the providers of this machine.
    pub fn providers_read(&mut self, providers: &[ProviderStatusView]) {
        self.stops = words_of_stops(providers);
    }

    /// The model the run goes on with: the one the person settled on, or the one it starts on.
    /// `None` when nothing says any that can run.
    #[must_use]
    pub fn goes_on_with(&self) -> Option<ModelChoice> {
        self.picked.clone().or_else(|| self.first_that_can_run())
    }

    /// Whether the person settled on a model. Until then [`Self::goes_on_with`] is a proposal,
    /// and moves when the lists arrive.
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        self.picked.is_some()
    }

    /// Whether the run goes on with the model and the effort it stopped with, for which
    /// [`same_model_button`] has the word.
    #[must_use]
    pub fn keeps_its_model(&self) -> bool {
        let was = self.stopped.model.as_ref().map(ModelChoice::from);
        let same = |choice: &ModelChoice| {
            let was = was.as_ref();
            was.is_some_and(|was| (&was.model, &was.effort) == (&choice.model, &choice.effort))
        };
        self.goes_on_with().is_none_or(|choice| same(&choice))
    }

    /// The model the request to go on asks for. `None` while the run keeps the one it has, and
    /// when no version is known to ask for.
    #[must_use]
    pub fn pick(&self) -> Option<ModelPick> {
        let choice = self.goes_on_with().filter(|_| !self.keeps_its_model())?;
        // A pick for a single reviewer is scoped to the stopped step.
        let step = self
            .stopped
            .review_role
            .as_ref()
            .map(|_| self.stopped.step.clone());
        let role = self
            .stopped
            .review_role
            .as_ref()
            .unwrap_or(&self.stopped.role);
        Some(ModelPick {
            step,
            role: Some(role.clone()),
            provider: Some(choice.model.provider),
            model: choice.model.id?,
            effort: choice.effort,
        })
    }

    /// The name of the provider of `choice`, to say apart from the model.
    #[must_use]
    pub fn provider_name(&self, choice: &ModelChoice) -> String {
        self.nothing_picked(Timestamp(0)).provider_name(choice)
    }

    #[must_use]
    pub fn pill(&self) -> ModelPill {
        let role = self.stopped.role.clone();
        let icon = self.stopped.icon;
        let Some(choice) = self.goes_on_with() else {
            return ModelPill {
                role,
                icon,
                label: CHOOSE_A_MODEL.to_owned(),
                provider: None,
                cli: None,
                spoken: CHOOSE_A_MODEL.to_owned(),
            };
        };
        let provider = self.provider_name(&choice);
        ModelPill {
            role,
            icon,
            label: choice.to_string(),
            spoken: format!("Model: {}", choice.spoken(&provider)),
            provider: Some(provider),
            cli: choice.cli,
        }
    }

    /// The picker, or `None` while it is closed.
    #[must_use]
    pub fn view(&self, now: Timestamp) -> Option<ModelsView> {
        let picker = self.picker.as_ref()?;
        let offer = self.offer(now);
        let sections = picker.sections(&offer);
        let reach = match self.stopped.review_role {
            Some(_) => FOR_THIS_REVIEWER,
            None => FROM_HERE_ON,
        };
        Some(ModelsView {
            search: picker.searched().to_owned(),
            no_match: picker.no_match(&sections),
            sections,
            dock: picker.dock(&offer, PICK_ONE),
            footer: self.lists.footer(reach, now),
        })
    }

    fn take(&mut self, taken: &Taken) {
        let in_force = self.goes_on_with();
        let Some(picker) = &mut self.picker else {
            return;
        };
        picker.note = None;
        match taken {
            Taken::Effort(level) => {
                let levels = |choice: &ModelChoice| self.lists.levels(&choice.model);
                let Some(choice) = in_force.filter(|choice| {
                    levels(choice).is_some_and(|levels| levels.all.contains(level))
                }) else {
                    return;
                };
                picker.wanted = Some(level.clone());
                self.picked = Some(ModelChoice {
                    effort: Some(level.clone()),
                    ..choice
                });
            }
            Taken::Model(model) => {
                let was = self.stopped.model.as_ref().map(ModelChoice::from);
                let was = was.filter(|was| was.model == *model);
                let came_back = in_force.as_ref().is_none_or(|now| now.model != *model);
                if let Some(was) = was.filter(|_| came_back) {
                    picker.wanted.clone_from(&was.effort);
                    self.picked = Some(was);
                    return;
                }
                if let Some(fit) = self.lists.fit(model, picker.wanted.as_deref()) {
                    picker.note = fit.note;
                    self.picked = Some(fit.choice);
                }
            }
        }
    }

    fn effort_in_use(&self) -> Option<String> {
        self.stopped.model.as_ref()?.effort.clone()
    }

    /// The model it stopped with while it can run, else the first model a provider offers that
    /// can, at the effort that was in use.
    fn first_that_can_run(&self) -> Option<ModelChoice> {
        let offer = self.nothing_picked(Timestamp(0));
        let runs = |provider: &ProviderId| {
            let ran_out = |list: &ProviderModelsView| list.out_of_quota_at.is_some();
            !self.stops.contains_key(provider) && !self.lists.of(provider).is_some_and(ran_out)
        };
        let was = self.stopped.model.as_ref().map(ModelChoice::from);
        let refused = self.stopped.refused.iter().map(ModelChoice::from);
        let refused: Vec<ModelRef> = refused.map(|choice| choice.model).collect();
        let can = |choice: &ModelChoice| {
            runs(&choice.model.provider)
                && !refused.contains(&choice.model)
                && offer.forbids(&choice.model, choice.cli).is_none()
        };
        let another = || {
            let providers = self.lists.providers().iter().map(|list| &list.provider);
            let models = providers.flat_map(|provider| self.lists.models_to_try(provider));
            let effort = self.effort_in_use();
            let fitted = models.filter_map(|model| self.lists.fit(&model, effort.as_deref()));
            fitted.map(|fit| fit.choice).find(can)
        };
        was.filter(can).or_else(another)
    }

    /// What the model is picked among.
    fn offer(&self, now: Timestamp) -> Offer<'_> {
        Offer {
            picked: self.goes_on_with(),
            ..self.nothing_picked(now)
        }
    }

    fn nothing_picked(&self, now: Timestamp) -> Offer<'_> {
        let known = |id: &ProviderId, cli: Option<KnownCli>| Provider {
            id: id.clone(),
            name: provider_name(id, cli),
            cli,
            starts: match self.stops.get(id) {
                Some(why) => Starts::No(why.clone()),
                None => Starts::Yes,
            },
            out_of_quota_at: None,
        };
        let was = self.stopped.model.as_ref();
        let cli_of = |id: &ProviderId| {
            let ran = was.filter(|was| was.provider == *id);
            ran.map_or_else(|| KnownCli::lookup(id.as_str()), |ran| ran.cli)
        };
        let mut ids = vec![&self.stopped.provider];
        ids.extend(self.stops.keys().filter(|id| **id != self.stopped.provider));
        let others = self.stopped.distinct.iter().flat_map(|distinct| {
            distinct.others.iter().map(|other| OtherReviewer {
                role: None,
                model: ModelChoice::from(other),
                must_differ_in: distinct.by,
            })
        });
        Offer {
            lists: &self.lists,
            providers: ids.into_iter().map(|id| known(id, cli_of(id))).collect(),
            others: others.collect(),
            picked: None,
            tagged: was.map(|was| (ModelChoice::from(was), WAS_IN_USE)),
            without: Vec::new(),
            now,
        }
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::model::ExactModel;
    use yunta_protocol::views::LaunchIssueView;

    use super::*;

    fn stopped() -> NextModel {
        NextModel::new(StoppedSessionView {
            step: "sort".parse().expect("a step"),
            role: "triage".parse().expect("a role"),
            icon: None,
            review_role: None,
            provider: "claude".parse().expect("a provider"),
            model: Some(ExactModel {
                provider: "claude".parse().expect("a provider"),
                cli: Some(KnownCli::Claude),
                id: "claude-haiku-5-5".into(),
                name: "Haiku 5.5".into(),
                effort: Some("low".into()),
            }),
            refused: Vec::new(),
            distinct: None,
        })
    }

    fn status(id: &str, code: Option<&str>) -> ProviderStatusView {
        let issue = code.map(|code| LaunchIssueView {
            code: code.into(),
            message: "nothing starts".into(),
            fix: "fix it".into(),
        });
        ProviderStatusView {
            id: id.into(),
            binary: id.into(),
            available: issue.is_none(),
            hosts: Vec::new(),
            loopback_ipc: false,
            agent_profile_models: BTreeMap::new(),
            gateway: None,
            issues: issue.into_iter().collect(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_step_is_tried_again_and_one_that_was_cut_goes_on() {
        use yunta_domain::event::FailureKind;
        use yunta_protocol::views::NodeFailureView;

        let script = yunta_testkit::new_run::NewRunScript::load().expect("the script parses");
        let mut run = script.recent_runs.into_iter().next().expect("a run");
        let node = serde_json::json!({
            "path": "sort", "kind": "agent", "in_walk": true, "standing": { "kind": "running" },
            "visits": 2,
        });
        run.route.nodes = vec![serde_json::from_value(node).expect("a step")];
        run.stopped_on = Some(stopped().stopped);
        run.stop_reason = Some(StopReason::Person);
        let failed = |visit: u32| NodeFailureView {
            node: "sort".parse().expect("a step"),
            visit,
            sign: None,
            at: Timestamp::example(),
            kind: FailureKind::Session,
            exit_code: None,
        };
        run.failures = vec![failed(1)];
        assert_eq!(
            same_model_button(&run),
            "Resume",
            "its second try was going on"
        );
        run.failures.push(failed(2));
        assert_eq!(same_model_button(&run), "Retry");
        run.failures.clear();
        run.stop_reason = Some(StopReason::ProviderLimit {
            come_back_at: Timestamp::example(),
        });
        assert_eq!(same_model_button(&run), "Retry");
    }

    #[test]
    fn another_model_or_another_effort_is_not_what_it_had() {
        let mut model = stopped();
        assert!(model.keeps_its_model());
        let other = StoppedSessionView {
            model: None,
            ..model.stopped.clone()
        };
        assert!(NextModel::new(other).keeps_its_model(), "nobody says which");
        let had = model.goes_on_with().expect("the model it had");
        model.picked = Some(ModelChoice {
            effort: Some("high".into()),
            ..had.clone()
        });
        assert!(!model.keeps_its_model());
        model.picked = Some(ModelChoice {
            model: ModelRef {
                id: Some("claude-opus-5-6".into()),
                ..had.model.clone()
            },
            ..had.clone()
        });
        assert!(!model.keeps_its_model());
        model.picked = Some(had);
        assert!(model.keeps_its_model());
    }

    /// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/model_picker_script.json`
    #[cfg(unix)]
    #[test]
    fn the_pill_keeps_the_role_when_a_reviewer_picks_another_provider() {
        let script = yunta_testkit::model_picker::ModelPickerScript::load().expect("picker lists");
        let mut model = NextModel::new(StoppedSessionView {
            review_role: Some("reader".parse().expect("a review role")),
            icon: Some(AgentProfileIcon::Owl),
            model: None,
            ..stopped().stopped
        });
        let before = model.pill();
        assert_eq!(before.role.as_str(), "triage");
        assert_eq!(before.icon, Some(AgentProfileIcon::Owl));
        assert_eq!(before.cli, None);
        let refresh = model.open().expect("the picker asks for models");
        let _ = model.models_listed(refresh, script.lists);
        let _ = model.act(PickerAction::Pick(ModelRef {
            provider: "codex".parse().expect("a provider"),
            id: Some("gpt-6.2-sol".into()),
        }));
        model.close();
        let after = model.pill();
        assert_eq!((after.role, after.icon), (before.role, before.icon));
        assert_eq!(after.cli, Some(KnownCli::Codex));
        let pick = model.pick().expect("the model changes");
        assert_eq!(pick.role.expect("a role").as_str(), "reader");
        assert_eq!(pick.model, "gpt-6.2-sol");
    }

    #[test]
    fn before_the_first_lists_the_picker_has_the_model_in_use_alone() {
        let mut model = stopped();
        assert_eq!(model.open(), Some(Refresh::Never));
        let view = model.view(Timestamp::example()).expect("it is open");
        let [claude] = view.sections.as_slice() else {
            panic!("one provider: {:?}", view.sections);
        };
        let rows = claude.rows.iter();
        let rows: Vec<_> = rows
            .map(|row| (row.label.as_str(), row.tag.as_deref(), row.picked))
            .collect();
        assert_eq!(rows, [("Haiku 5.5", Some(WAS_IN_USE), true)]);
        assert_eq!(claude.status.as_deref(), Some("Checking…"));
        assert_eq!(view.footer.checked, "Checking…");
    }

    #[test]
    fn a_closed_picker_takes_nothing() {
        let mut model = stopped();
        assert_eq!(model.act(PickerAction::LookForNew), None);
        assert_eq!(model.act(PickerAction::PickNext), None);
        model.close();
        assert!(!model.is_settled(), "closing it settles only what was open");
        assert_eq!(model.view(Timestamp::example()), None);
    }

    #[test]
    fn closing_settles_on_the_model_on_screen() {
        let mut model = stopped();
        let _ = model.open();
        model.close();
        assert!(model.is_settled());
        model.providers_read(&[status("claude", Some("provider_login_missing"))]);
        let goes_on = model.goes_on_with().map(|choice| choice.to_string());
        assert_eq!(goes_on.as_deref(), Some("Haiku 5.5 · Low"));
    }

    #[test]
    fn a_provider_that_starts_again_is_no_longer_passed_over() {
        let mut model = stopped();
        model.providers_read(&[status("claude", Some("provider_login_missing"))]);
        assert_eq!(model.goes_on_with(), None);
        model.providers_read(&[status("claude", None)]);
        assert!(model.goes_on_with().is_some());
    }

    #[test]
    fn a_question_with_no_answer_is_asked_again() {
        let mut model = stopped();
        assert_eq!(model.shown(), Some(Refresh::Never));
        assert_eq!(model.open(), None, "it is on its way");
        model.models_unlisted(Refresh::Never);
        assert_eq!(model.open(), Some(Refresh::Never));
    }
}
