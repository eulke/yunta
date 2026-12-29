//! Several choices that hold at once, as the one a person reads.
//!
//! It is only for telling. What a step may do is asked of each choice by itself, because no form
//! writes all of them: where one names the places to go on in and others name theirs or their
//! cases, this holds the places that every one of them leaves whole.

use super::{Cases, Choice, OutsidePlan};
use crate::path_pattern::{is_within, PathPattern};

/// Choices that hold at once. With none, a step goes on.
#[derive(Debug, Clone, Default)]
pub struct Together<'a>(Vec<&'a OutsidePlan>);

impl<'a> FromIterator<&'a OutsidePlan> for Together<'a> {
    fn from_iter<I: IntoIterator<Item = &'a OutsidePlan>>(all: I) -> Self {
        Self(all.into_iter().collect())
    }
}

impl Together<'_> {
    /// All of them as one choice.
    #[must_use]
    pub fn as_one(&self) -> OutsidePlan {
        let strictest = self.0.iter().map(|said| said.choice()).max();
        match strictest.unwrap_or(Choice::GoOn) {
            Choice::GoOn => OutsidePlan::GoOn,
            Choice::AskSome => self.cases().map_or(OutsidePlan::GoOn, OutsidePlan::AskSome),
            Choice::Ask => OutsidePlan::Ask {
                go_on_in: self.goes_on_in(),
            },
            Choice::Never => OutsidePlan::Never,
        }
    }

    /// The places that somebody named to go on in and where every other choice goes on too.
    pub(super) fn goes_on_in(&self) -> Vec<PathPattern> {
        let named = self.0.iter().filter_map(|said| match said {
            OutsidePlan::Ask { go_on_in } => Some(go_on_in),
            OutsidePlan::GoOn | OutsidePlan::AskSome(_) | OutsidePlan::Never => None,
        });
        let mut places: Vec<PathPattern> = Vec::new();
        for place in named.flatten() {
            let everybody = self.0.iter().all(|said| goes_on_somewhere_in(said, place));
            if everybody && !places.contains(place) {
                places.push(place.clone());
            }
        }
        places
    }

    /// The cases of everybody who asks in some: the places of all, and the fewest files.
    pub(super) fn cases(&self) -> Option<Cases> {
        let mut ask_in: Vec<PathPattern> = Vec::new();
        let mut ask_after_files = None;
        for said in &self.0 {
            let OutsidePlan::AskSome(cases) = said else {
                continue;
            };
            for place in cases.ask_in() {
                if !ask_in.contains(place) {
                    ask_in.push(place.clone());
                }
            }
            let fewest = ask_after_files.into_iter().chain(cases.ask_after_files());
            ask_after_files = fewest.min();
        }
        Cases::new(ask_in, ask_after_files)
    }
}

/// Whether a step goes on by itself in some file of `place`, by what `said` says alone.
fn goes_on_somewhere_in(said: &OutsidePlan, place: &PathPattern) -> bool {
    match said {
        OutsidePlan::GoOn => true,
        OutsidePlan::AskSome(cases) => !is_within(place.as_str(), cases.ask_in()),
        OutsidePlan::Ask { go_on_in } => is_within(place.as_str(), go_on_in),
        OutsidePlan::Never => false,
    }
}
