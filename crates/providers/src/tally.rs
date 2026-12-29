//! What the requests of one turn add up to, by the model that answered each.
//!
//! A driver adds each request as its CLI reports it. When the CLI also counts the turn as a whole,
//! [`Tally::settle`] makes the tally add up to that count, which is the one that holds.

use yunta_domain::spend::TokenTotals;

use crate::port::ModelUsage;

/// One entry for each model, in the order they first answered.
#[derive(Debug, Default)]
pub(crate) struct Tally(Vec<(Option<String>, TokenTotals)>);

impl Tally {
    pub(crate) fn add(&mut self, model: Option<String>, tokens: TokenTotals) {
        if tokens.is_zero() {
            return;
        }
        match self.0.iter_mut().find(|(known, _)| *known == model) {
            Some((_, sum)) => *sum = sum.plus(tokens),
            None => self.0.push((model, tokens)),
        }
    }

    pub(crate) fn tokens(&self) -> TokenTotals {
        self.0
            .iter()
            .fold(TokenTotals::default(), |sum, (_, tokens)| sum.plus(*tokens))
    }

    /// Makes it add up to `whole`. What the requests left out is `model`'s, and so is all of it
    /// when they said more than there was: nobody knows then which of them was wrong.
    pub(crate) fn settle(&mut self, whole: TokenTotals, model: Option<String>) {
        let known = self.tokens();
        if !whole.goes_on_from(&known) {
            self.0.clear();
        }
        self.add(model, whole.since(self.tokens()));
    }

    pub(crate) fn into_models(self) -> Vec<ModelUsage> {
        let models = self.0.into_iter().map(|(model, tokens)| ModelUsage {
            model,
            tokens,
            reported: None,
        });
        models.collect()
    }
}
