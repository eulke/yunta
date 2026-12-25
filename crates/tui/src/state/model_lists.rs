//! Who in the terminal waits for the lists of models, and when it asks for them.
//!
//! Every place that shows models keeps lists of its own, because
//! [`ModelLists`](yunta_render::model_picker::ModelLists) says when a place asks and which answer
//! it waits for. One answer of the daemon says the same to all of them, so it goes to every place,
//! and what they ask next goes once: to add a place, give it the answers in
//! [`TuiApp::take_model_lists`] and [`TuiApp::model_lists_failed`].
//!
//! The lists of [`TuiApp::model_lists`] are the ones Providers shows. The terminal asks for them as
//! it starts, for what the daemon already has: only a place that shows models makes a CLI answer.

use yunta_protocol::methods::ModelRefresh;
use yunta_protocol::views::ProviderModelsView;

use super::{ScreenId, TuiApp};
use crate::intent::Effect;

pub(super) const fn ask(refresh: ModelRefresh) -> Effect {
    Effect::GetProviderModels { refresh }
}

impl TuiApp {
    /// What to ask when the daemon answers for the first time or comes back: nothing, once there
    /// are lists and nobody looks at them.
    pub(super) fn model_lists_wanted(&mut self) -> Option<Effect> {
        let has_lists = !self.model_lists.providers().is_empty();
        if has_lists && self.screen != ScreenId::Providers {
            return None;
        }
        self.model_lists.opened().map(ask)
    }

    /// Reads what Providers shows.
    pub(super) fn read_providers(&mut self) -> Vec<Effect> {
        let mut effects = vec![Effect::GetProviderStatus];
        effects.extend(self.model_lists.opened().map(ask));
        effects
    }

    pub(super) fn look_for_new_models(&mut self) -> Option<Effect> {
        self.model_lists.look_for_new().map(ask)
    }

    /// Gives the answer to the question `refresh` to every place, and returns what they ask next.
    pub(super) fn take_model_lists(
        &mut self,
        refresh: ModelRefresh,
        lists: &[ProviderModelsView],
    ) -> Vec<Effect> {
        self.model_lists_error = None;
        let mut effects = Vec::new();
        if let Some(next) = self.model_lists.listed(refresh, lists.to_vec()) {
            if self.screen == ScreenId::Providers {
                effects.push(ask(next));
            } else {
                self.model_lists.unanswered(next);
            }
        }
        let last = self.provider_ids().len().saturating_sub(1);
        self.selected_provider = self.selected_provider.min(last);
        let going_on = self.going_on.as_mut();
        let next = going_on.and_then(|on| on.next.models_listed(refresh, lists.to_vec()));
        let mut asked: Vec<Effect> = next.map(ask).into_iter().collect();
        for cfg in [&mut self.person_config, &mut self.project_config] {
            let runners = &mut cfg.fields.runners.settings;
            asked.extend(runners.models_listed(refresh, lists.to_vec()).map(ask));
        }
        asked.extend(self.models_in_new_runs(refresh, Some(lists)));
        for asked in asked {
            if !effects.contains(&asked) {
                effects.push(asked);
            }
        }
        effects
    }

    /// The question `refresh` got no answer: every place keeps what it has.
    pub(super) fn model_lists_failed(&mut self, refresh: ModelRefresh) {
        self.model_lists.unanswered(refresh);
        if let Some(on) = &mut self.going_on {
            on.next.models_unlisted(refresh);
        }
        for cfg in [&mut self.person_config, &mut self.project_config] {
            cfg.fields.runners.settings.models_unlisted(refresh);
        }
        self.models_in_new_runs(refresh, None);
    }
}
