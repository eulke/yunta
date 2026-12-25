//! The model a stopped session goes on with, which every window of the app sees the same.
//!
//! [`NextModel`] has the rules. This module says which stopped sessions a person can go on from,
//! keeps one [`NextModel`] for each of them, and fixes the pick at the moment they ask for it.
//! What a person picked stays until the run stops on another session.

use std::time::{Duration, Instant};

use yunta_domain::event::RunStatus;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::model::ModelPick;
use yunta_protocol::methods::ModelRefresh;
use yunta_protocol::views::{ProviderModelsView, ProviderStatusView, RunView, StoppedSessionView};
use yunta_render::next_model::NextModel;

use crate::workspace::{DesktopStore, WindowOrigin, CONFIRMATION_ARM_LOCK_MS};

/// The option of a failure decision that opens the session again, the one that takes a model.
const RETRY: &str = "retry";

/// Time to read what the resume does. Past it the person asks again.
const REVIEW_STANDS: Duration = Duration::from_secs(30);

/// Where a person goes on from a stopped session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StoppedPlace {
    /// A stopped run, with a resume.
    Run(RunId),
    /// A decision about a session that failed, with a retry.
    Decision(DecisionId),
}

/// The model a person goes on with: what the request carries, and how it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextPick {
    pub pick: ModelPick,
    /// `Opus 5.6 · High`.
    pub words: String,
}

/// A resume a person asked for and has yet to confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeReview {
    pub run: RunId,
    /// The run they were looking at. Another revision asks again.
    pub revision: u64,
    pub at: Instant,
    /// Absent to go on with the model the run has.
    pub with: Option<NextPick>,
}

impl DesktopStore {
    /// The session at `place`, while this person can go on from it.
    fn stopped_session(&self, place: &StoppedPlace) -> Option<&StoppedSessionView> {
        match place {
            StoppedPlace::Run(id) => self.stopped_run(id)?.stopped_on.as_ref(),
            StoppedPlace::Decision(id) => {
                let decision = self.loaded_decisions.get(id)?;
                let mut menu = decision.menu.iter();
                let retries = menu.any(|entry| entry.offered && entry.option.as_str() == RETRY);
                let answers = self.online()
                    && decision.open
                    && self.can_answer_decision(id)
                    && !self.stale_decisions.contains(id);
                decision.stopped_on.as_ref().filter(|_| retries && answers)
            }
        }
    }

    /// The stopped run `id`, while this person can resume it.
    fn stopped_run(&self, id: &RunId) -> Option<&RunView> {
        let run = self.runs.iter().find(|run| run.id == *id)?;
        let resumes = run.status == RunStatus::Stopped && self.online() && self.can_control_run(id);
        resumes.then_some(run)
    }

    /// What the session at `place` goes on with.
    pub(crate) fn going_on(&self, place: &StoppedPlace) -> Option<&NextModel> {
        let stopped = self.stopped_session(place)?;
        let next = self.next_models.get(place)?;
        (next.stopped_on() == stopped).then_some(next)
    }

    /// Follows what is at `place`, once it is on screen. Gives the `provider.models` to send for
    /// a session that was not there before.
    pub(crate) fn follow_stopped(&mut self, place: &StoppedPlace) -> Option<ModelRefresh> {
        if self.going_on(place).is_some() {
            return None;
        }
        let stopped = self.stopped_session(place)?;
        let mut next = NextModel::new(stopped.clone());
        next.providers_read(&self.providers);
        let refresh = next.shown();
        self.next_models.insert(place.clone(), next);
        refresh
    }

    /// Takes a `step` with the model at `place`. Gives the `provider.models` to send.
    pub(crate) fn step_next_model(
        &mut self,
        place: &StoppedPlace,
        step: impl FnOnce(&mut NextModel) -> Option<ModelRefresh>,
    ) -> Option<ModelRefresh> {
        self.going_on(place)?;
        self.next_models.get_mut(place).and_then(step)
    }

    /// The daemon answered the `provider.models` sent with `refresh` for `place`: with `lists`,
    /// or with none it could give.
    pub(crate) fn next_models_listed(
        &mut self,
        place: &StoppedPlace,
        refresh: ModelRefresh,
        lists: Option<Vec<ProviderModelsView>>,
    ) -> Option<ModelRefresh> {
        let next = self.next_models.get_mut(place)?;
        match lists {
            Some(lists) => next.models_listed(refresh, lists),
            None => {
                next.models_unlisted(refresh);
                None
            }
        }
    }

    /// What `provider.status` says of the providers, for every place that shows them.
    pub(crate) fn providers_read(&mut self, providers: Vec<ProviderStatusView>) {
        for next in self.next_models.values_mut() {
            next.providers_read(&providers);
        }
        self.providers = providers;
    }

    /// The model `place` goes on with now. `None` when nothing says any that can run.
    pub(crate) fn next_pick(&self, place: &StoppedPlace) -> Option<NextPick> {
        let next = self.going_on(place)?;
        Some(NextPick {
            words: next.goes_on_with()?.to_string(),
            pick: next.pick()?,
        })
    }

    /// The resume of `run` this person asked for, while the run stands as they saw it.
    pub(crate) fn resume_under_review(&self, run: &RunView) -> Option<&ResumeReview> {
        self.resume_review.as_ref().filter(|review| {
            review.run == run.id
                && review.revision == run.revision
                && review.at.elapsed() < REVIEW_STANDS
        })
    }

    /// Asks this person to confirm the resume of `run`, with the model they picked or with the
    /// one it has.
    pub(crate) fn review_resume(&mut self, run: &RunId, with: Option<NextPick>) {
        self.resume_review = self.stopped_run(run).map(|run| ResumeReview {
            run: run.id.clone(),
            revision: run.revision,
            at: Instant::now(),
            with,
        });
    }

    /// This person confirms the resume of `run`. Gives it when it can go, and leaves it waiting
    /// when the press came with the one that asked for it.
    pub(crate) fn confirm_resume(&mut self, run: &RunId) -> Option<ResumeReview> {
        let run = self.stopped_run(run);
        let Some(review) = run.and_then(|run| self.resume_under_review(run)) else {
            self.resume_review = None;
            return None;
        };
        if review.at.elapsed() < Duration::from_millis(CONFIRMATION_ARM_LOCK_MS) {
            return None;
        }
        self.resume_review.take()
    }

    /// Opens the confirmation of a retry of `decision` with the model on its control.
    pub(crate) fn arm_next_model(
        &mut self,
        decision: DecisionId,
        source: WindowOrigin,
        now: Instant,
    ) {
        let (Some(with), Some(loaded), Ok(retry)) = (
            self.next_pick(&StoppedPlace::Decision(decision.clone())),
            self.loaded_decisions.get(&decision),
            OptionId::parse(RETRY),
        ) else {
            return;
        };
        self.arm_confirmation(loaded.run.clone(), decision.clone(), retry, source, now);
        let armed = self.armed_confirmation.as_mut();
        if let Some(armed) = armed.filter(|armed| armed.decision_id == decision) {
            // The engine words a retry that changes nothing.
            armed.label = None;
            armed.consequence = format!("The run goes on with {} from this step on.", with.words);
            armed.with = Some(with);
        }
    }
}
