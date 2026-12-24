//! The model a stopped session goes on with, where the terminal offers it: the window of a stopped
//! run, and a decision about a session that failed.
//!
//! [`NextModel`] has the rules. This module says which stopped session is on display, keeps one
//! [`NextModel`] for it, and gives its keys to [`super::model_picker`]. Both places are the same to
//! it: `o` opens the picker, and what goes on carries [`TuiApp::next_pick`].

use surco_tty::KeyEvent;
use yunta_domain::event::RunStatus;
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::model::ModelPick;
use yunta_protocol::methods::Method;
use yunta_protocol::views::{RunView, StoppedSessionView};
use yunta_render::model_picker::{ModelRef, PickerAction};
use yunta_render::next_model::{same_model_button, NextModel};

use super::model_lists::ask;
use super::model_picker::{as_open, ModelKeys, OpenModels, Step};
use super::{ScreenId, TuiApp, UpdateOutcome};
use crate::intent::Effect;

/// The option of a failure decision that opens the session again, the one that takes a model.
pub(crate) const RETRY: &str = "retry";

/// A stopped session and the model it goes on with.
#[derive(Debug, Clone)]
pub struct GoingOn {
    run: RunId,
    pub(crate) next: NextModel,
    pub(crate) keys: ModelKeys,
}

impl TuiApp {
    /// The stopped session on display that this person can go on from.
    fn stopped_session(&self) -> Option<(&RunId, &StoppedSessionView)> {
        match self.screen {
            ScreenId::RunMap | ScreenId::LiveSession => {
                let run = self.active_run.as_ref()?;
                let resumes =
                    run.status == RunStatus::Stopped && self.session_control(Method::RunResume);
                Some((&run.id, run.stopped_on.as_ref().filter(|_| resumes)?))
            }
            ScreenId::PlanReview => {
                let decision = &self.plan_review.as_ref()?.decision;
                let mut menu = decision.menu.iter();
                let retries = menu.any(|entry| entry.offered && entry.option.as_str() == RETRY);
                let answers = decision.open && retries && self.can_answer(decision);
                let stopped = decision.stopped_on.as_ref().filter(|_| answers)?;
                Some((&decision.run, stopped))
            }
            _ => None,
        }
    }

    /// What the stopped session on display goes on with.
    pub(crate) fn going_on(&self) -> Option<&GoingOn> {
        let (run, stopped) = self.stopped_session()?;
        let here = |on: &&GoingOn| on.run == *run && on.next.stopped_on() == stopped;
        self.going_on.as_ref().filter(here)
    }

    /// `GPT 6.3 Astra · Low`, or `None` when nothing says a model that can run.
    pub(crate) fn goes_on_with(&self) -> Option<String> {
        let choice = self.going_on()?.next.goes_on_with()?;
        Some(choice.to_string())
    }

    /// What going on from `run` is called: `Continue` with another model than it had.
    pub(crate) fn go_on_word(&self, run: &RunView) -> &'static str {
        let on = self.going_on().filter(|on| on.run == run.id);
        if on.is_some_and(|on| !on.next.keeps_its_model()) {
            "Continue"
        } else {
            same_model_button(run)
        }
    }

    /// What the request to go on carries.
    pub(super) fn next_pick(&self) -> Option<ModelPick> {
        self.going_on()?.next.pick()
    }

    pub(crate) fn picks_next_model(&self) -> bool {
        self.going_on().is_some_and(|on| on.next.is_open())
    }

    /// Follows the stopped session on display, once a step or an answer changed it. What a person
    /// picked for a session stays until another one is on display.
    pub(super) fn follow_stopped_session(&mut self) -> Option<Effect> {
        if self.going_on().is_some() {
            return None;
        }
        let (run, stopped) = self.stopped_session()?;
        let mut on = GoingOn {
            run: run.clone(),
            next: NextModel::new(stopped.clone()),
            keys: ModelKeys::default(),
        };
        on.next.providers_read(&self.providers);
        let refresh = on.next.shown();
        self.going_on = Some(on);
        refresh.map(ask)
    }

    /// Opens the picker, when there is a stopped session to pick for.
    pub(super) fn open_next_model(&mut self) -> UpdateOutcome {
        if self.going_on().is_none() {
            return UpdateOutcome::ignored();
        }
        let refresh = self.going_on.as_mut().and_then(|on| {
            on.keys = ModelKeys::default();
            on.next.open()
        });
        UpdateOutcome::handled(refresh.map(ask).into_iter().collect())
    }

    /// Closes the picker, which settles on the model it shows. Says whether it was open.
    pub(super) fn close_next_model(&mut self) -> bool {
        let open = self.picks_next_model();
        if let Some(on) = self.going_on.as_mut().filter(|_| open) {
            on.next.close();
        }
        open
    }

    pub(super) fn handle_next_model_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        self.step_in_next_model(|keys, open| keys.press(key, open))
    }

    pub(super) fn paste_in_next_model(&mut self, raw: &str) -> UpdateOutcome {
        self.step_in_next_model(|keys, open| keys.paste(raw, open))
    }

    fn step_in_next_model(
        &mut self,
        step: impl FnOnce(&mut ModelKeys, &OpenModels<'_, ModelRef>) -> Step<ModelRef>,
    ) -> UpdateOutcome {
        // The keys do not read when the lists came.
        let on = self.going_on.as_mut();
        let Some((on, models)) = on.and_then(|on| on.next.view(Timestamp(0)).map(|at| (on, at)))
        else {
            return UpdateOutcome::ignored();
        };
        let refresh = match step(&mut on.keys, &as_open(&models)) {
            Step::Act(action) => on.next.act(action),
            Step::TakeFirstMatch => {
                let refresh = on.next.act(PickerAction::TakeFirstMatch);
                on.next.close();
                refresh
            }
            Step::Done | Step::Back => {
                on.next.close();
                None
            }
            Step::Nothing | Step::FollowLatest => None,
        };
        UpdateOutcome::handled(refresh.map(ask).into_iter().collect())
    }
}
