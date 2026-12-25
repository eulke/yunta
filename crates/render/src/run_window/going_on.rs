//! The model a run goes on with after a session of it stopped.
//!
//! A person goes on from a stopped run, or from the question about a step that failed. Both have
//! two ways: `Resume` or `Retry` keeps the model the session had, and `Continue` takes another
//! one. The pill beside them says which one and opens the picker. `Continue` is there only while
//! the pill says another model, so no two buttons do the same.
//!
//! [`NextModel`] has the rules of the pick. This module says which session the box is about and
//! keeps one [`NextModel`] for each the run waits on. The pick is fixed when its confirmation
//! opens: a list that arrives later changes no name somebody already read.

use yunta_domain::model::ModelPick;
use yunta_protocol::methods::ModelRefresh;
use yunta_protocol::views::{ProviderModelsView, ProviderStatusView, StoppedSessionView};

use super::writing::{button, Button, Press};
use super::*;
use crate::model_picker::{ModelsView, PickerAction};
use crate::next_model::NextModel;

/// What a person does with the model on the pill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelAct {
    /// Opens the picker.
    Open,
    /// Takes a step inside it.
    Step(PickerAction),
    /// Closes it, which settles on the model it shows.
    Close,
}

/// Where a person goes on from. The same session can stop twice, the second time because its account
/// ran out, so what was read about the models at one stop is asked again at the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Stop {
    /// The question about a step that failed.
    Failure(DecisionId),
    /// The whole run, for this reason.
    Run(Option<StopReason>),
}

/// Another model than the one a session had, as it was when its confirmation opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NextPick {
    stopped_on: StoppedSessionView,
    pub(super) pick: ModelPick,
    /// `GPT 6.2 Sol · Medium`.
    pub(super) name: String,
}

impl NextPick {
    /// How far it reaches, as a person reads it before they sign.
    pub(super) fn reaches(&self) -> String {
        let name = &self.name;
        match &self.stopped_on.role {
            Some(role) => format!("Only the reviewer {role} uses {name}, in this run."),
            None => format!("This run uses {name} from this step on."),
        }
    }
}

/// Asks who ran out of quota, what each provider has and which of them start.
fn ask_for_models(next: &mut NextModel) -> Reaction {
    let lists = next.shown().map(Call::ReadModels);
    Reaction {
        send: lists.into_iter().chain([Call::ReadProviders]).collect(),
        ..Reaction::default()
    }
}

impl RunWindow {
    /// The sessions a person has yet to go on from.
    fn stopped_sessions(&self) -> impl Iterator<Item = &StoppedSessionView> {
        let run = self.run.iter().filter_map(|run| run.stopped_on.as_ref());
        let views = self.desks.values().filter_map(|desk| desk.view.as_ref());
        run.chain(views.filter_map(|view| view.stopped_on.as_ref()))
    }

    /// Whether what `pick` is for still waits.
    pub(super) fn waits_for(&self, pick: &NextPick) -> bool {
        let mut stopped = self.stopped_sessions();
        stopped.any(|session| *session == pick.stopped_on)
    }

    /// The session the box is about and its stop, while the reader can go on from it.
    fn stopped_in_the_box(&self) -> Option<(Stop, &StoppedSessionView)> {
        match &self.addressee()?.to {
            AddresseeKind::Decision { decision } => {
                let (view, _) = self.retry_in_the_box()?;
                let stop = Stop::Failure(decision.clone());
                Some((stop, view.stopped_on.as_ref()?))
            }
            AddresseeKind::NextRun { .. } if self.allows(&RunAct::Resume) => {
                let run = self.run.as_ref()?;
                let stop = Stop::Run(run.stop_reason.clone());
                Some((stop, run.stopped_on.as_ref()?))
            }
            AddresseeKind::NextRun { .. }
            | AddresseeKind::Session { .. }
            | AddresseeKind::NextAgent { .. } => None,
        }
    }

    /// The decision in the box and its option that runs the failed step again, while it is offered.
    fn retry_in_the_box(&self) -> Option<(&DecisionView, &OptionId)> {
        let desk = self.desks.get(self.decision_in_the_box()?)?;
        let view = desk.view.as_ref()?;
        let mut offered = view.menu.iter().filter(|entry| entry.offered);
        let retry = offered.find(|entry| entry.option.as_str() == RETRY)?;
        Some((view, &retry.option))
    }

    fn next_model(&self) -> Option<&NextModel> {
        let (_, stopped) = self.stopped_in_the_box()?;
        let mut next = self.next_models.iter().map(|(_, next)| next);
        next.find(|next| next.stopped_on() == stopped)
    }

    fn next_model_mut(&mut self) -> Option<&mut NextModel> {
        let stopped = self.stopped_in_the_box()?.1.clone();
        let mut next = self.every_next_model();
        next.find(|next| *next.stopped_on() == stopped)
    }

    pub(super) fn every_next_model(&mut self) -> impl Iterator<Item = &mut NextModel> {
        self.next_models.iter_mut().map(|(_, next)| next)
    }

    /// Once the box is about a session that stopped, asks what it can go on with, and again each
    /// time it stops. A pick goes away with the session it was for.
    pub(super) fn follow_the_stops(&mut self) -> Reaction {
        let waits: Vec<StoppedSessionView> = self.stopped_sessions().cloned().collect();
        self.next_models
            .retain(|(_, next)| waits.contains(next.stopped_on()));
        let in_the_box = self.stopped_in_the_box().filter(|_| self.open);
        let Some((stop, session)) = in_the_box.map(|(stop, session)| (stop, session.clone()))
        else {
            return Reaction::default();
        };
        let mut known = self.next_models.iter_mut();
        match known.find(|(_, next)| *next.stopped_on() == session) {
            Some((asked_at, _)) if *asked_at == stop => Reaction::default(),
            Some((asked_at, next)) => {
                *asked_at = stop;
                ask_for_models(next)
            }
            None => {
                let mut next = NextModel::new(session);
                let asks = ask_for_models(&mut next);
                self.next_models.push((stop, next));
                asks
            }
        }
    }

    /// The window shows again: a list can be old, and an account out of quota can have some again.
    pub(super) fn ask_for_models_again(&mut self) -> Reaction {
        let next = self.next_model_mut();
        next.map(ask_for_models).unwrap_or_default()
    }

    /// Whether the first answer about the models is on its way. It says which button goes on with
    /// what, so until it lands the box has none that a person could miss.
    #[must_use]
    pub fn waits_for_models(&self) -> bool {
        self.next_model()
            .is_some_and(NextModel::waits_for_its_lists)
    }

    pub(super) fn model_act(&mut self, act: ModelAct) -> Reaction {
        let is_on = self.link == Link::Online && self.confirming.is_none();
        let Some(next) = self.next_model_mut().filter(|_| is_on) else {
            return Reaction::default();
        };
        let refresh = match act {
            ModelAct::Open => next.open(),
            ModelAct::Step(step) => next.act(step),
            ModelAct::Close => {
                next.close();
                None
            }
        };
        let ask = refresh.map(Call::ReadModels);
        ask.map(Reaction::send).unwrap_or_default()
    }

    /// Something else than the picker has the person: it closes on the model it shows.
    pub(super) fn close_the_picker(&mut self) {
        self.every_next_model().for_each(NextModel::close);
    }

    /// The picker of models, or `None` while it is closed.
    #[must_use]
    pub fn models(&self, now: Timestamp) -> Option<ModelsView> {
        self.next_model()?.view(now)
    }

    /// The buttons that go on from what the box is about: `same`, which keeps the model the session
    /// had, and [`Press::Continue`] while the pill says another one. The pill goes with the one that
    /// takes what it says.
    pub(super) fn ways_on(&self, same: Button) -> Vec<Button> {
        let Some(next) = self.next_model() else {
            return vec![same];
        };
        let model = Some(next.pill());
        if next.keeps_its_model() {
            return vec![Button { model, ..same }];
        }
        // Another one leads when a person picked it, or when the one it had cannot run. Nobody knows
        // that of a session whose model nobody knows.
        let leads = next.is_settled() || next.stopped_on().model.is_some();
        let another = Button {
            main: same.main && leads,
            model,
            ..button(Press::Continue, "Continue")
        };
        let main = same.main && !leads;
        vec![Button { main, ..same }, another]
    }

    /// Opens the confirmation of going on with the model on the pill.
    pub(super) fn ask_to_continue(&mut self, now: Timestamp) -> Reaction {
        let with = self.next_model().and_then(|next| {
            Some(NextPick {
                stopped_on: next.stopped_on().clone(),
                pick: next.pick()?,
                name: next.goes_on_with()?.to_string(),
            })
        });
        let Some(with) = with else {
            return Reaction::default();
        };
        let retry = self.retry_in_the_box().map(|(_, retry)| retry.clone());
        let reaction = match retry {
            Some(retry) => self.press_option(&retry, now),
            None => self.ask_to(RunAct::Resume, now),
        };
        self.confirm_with(with);
        reaction
    }

    // What the daemon answers.

    /// The lists of models, as `provider.models` gave them for `refresh`.
    pub fn models_read(&mut self, refresh: ModelRefresh, lists: &[ProviderModelsView]) -> Reaction {
        let next = self.every_next_model();
        let asks = next.filter_map(|next| next.models_listed(refresh, lists.to_vec()));
        Reaction {
            send: asks.map(Call::ReadModels).collect(),
            ..Reaction::default()
        }
    }

    /// `provider.models` could not say. The person goes on with what is known.
    pub fn models_unread(&mut self, refresh: ModelRefresh) -> Reaction {
        self.every_next_model()
            .for_each(|next| next.models_unlisted(refresh));
        Reaction::default()
    }

    /// Which providers start and why the others do not, as `provider.status` says it.
    pub fn providers_read(&mut self, providers: &[ProviderStatusView]) -> Reaction {
        self.every_next_model()
            .for_each(|next| next.providers_read(providers));
        Reaction::default()
    }
}
