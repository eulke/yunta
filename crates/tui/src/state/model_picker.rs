//! The keys of an open model picker, the same in its three places: a row of New run, the model a
//! stopped run goes on with, and the rule of an agent profile in Settings.
//!
//! What a picker shows and what each step does to it is [`yunta_render::model_picker`]'s. Here is
//! only what a terminal has beside it: where the keys are ([`Spot`]) and the text cursor of the
//! search. A place gives a key and its [`OpenModels`] to [`ModelKeys::press`], and does the
//! [`Step`] it answers with. A place with keys of its own takes them first, and only while the
//! keys are not in the search, which [`ModelKeys::writes`] says.
//!
//! The arrows pick as they move, so the keys are on the picked row and there is no cursor to keep.
//! The one stop of the list that is not a model is the fold of older versions.

use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::id::ProviderId;
use yunta_render::model_picker::{
    Dock, EffortNote, EffortView, ModelRef, ModelsView, PickerAction, Row, Section, SEARCH_MODELS,
};

use crate::intent::TextEditBuffer;

/// What the keys are on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Spot {
    /// The row of the picked model.
    #[default]
    List,
    Search,
    /// The fold of the older versions of a provider.
    Older(ProviderId),
    Effort,
    /// The action that follows the family of an old version.
    FollowLatest,
    /// The action that gives the model's own effort back.
    OwnEffort,
    LookForNew,
}

/// Where the keys are in an open picker, and what the person writes in its search.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModelKeys {
    spot: Spot,
    pub(crate) search: TextEditBuffer,
}

/// An open picker as the keys and the painter read it, whatever its rows stand for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenModels<'a, P> {
    /// What the search reads while it is empty. `None` where there is none.
    pub(crate) search: Option<&'static str>,
    pub(crate) sections: &'a [Section<P>],
    /// What it says in place of the sections.
    pub(crate) no_match: Option<&'a str>,
    pub(crate) dock: &'a Dock,
    /// The words of the action that follows the family of an old version.
    pub(crate) follow_latest: Option<&'a str>,
}

/// An open picker of exact models, as the keys and the painter of every picker read it.
pub(crate) fn as_open(models: &ModelsView) -> OpenModels<'_, ModelRef> {
    OpenModels {
        search: Some(SEARCH_MODELS),
        sections: &models.sections,
        no_match: models.no_match.as_deref(),
        dock: &models.dock,
        follow_latest: None,
    }
}

/// What a key does in a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step<P> {
    Nothing,
    Act(PickerAction<P>),
    /// Takes the first match of the search and closes the picker.
    TakeFirstMatch,
    FollowLatest,
    /// Closes the picker.
    Done,
    /// One level back, or out of the picker.
    Back,
}

/// A stop of the list, from the top.
enum Stop<'a, P> {
    Row { picks: &'a P, picked: bool },
    Older(&'a ProviderId),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Next,
    Previous,
    First,
    Last,
}

impl<P> OpenModels<'_, P> {
    /// The words of the action that gives the model's own effort back, while there is one.
    pub(crate) fn own_effort(&self) -> Option<&str> {
        match &self.dock.effort {
            EffortView::Levels {
                note: Some(EffortNote::TakeOwn(words)),
                ..
            } => Some(words),
            _ => None,
        }
    }

    /// Where Tab stops, in order.
    fn spots(&self) -> Vec<Spot> {
        let has_levels = matches!(self.dock.effort, EffortView::Levels { .. });
        [
            (Spot::Search, self.search.is_some()),
            (Spot::List, true),
            (Spot::Effort, has_levels),
            (Spot::FollowLatest, self.follow_latest.is_some()),
            (Spot::OwnEffort, self.own_effort().is_some()),
            (Spot::LookForNew, true),
        ]
        .into_iter()
        .filter_map(|(spot, is_there)| is_there.then_some(spot))
        .collect()
    }

    fn stops(&self) -> Vec<Stop<'_, P>> {
        let mut stops = Vec::new();
        for section in self.sections {
            stops.extend(row_stops(&section.rows));
            if let Some(older) = &section.older {
                stops.push(Stop::Older(&section.provider));
                stops.extend(row_stops(&older.rows));
            }
        }
        stops
    }
}

/// The rows a person can stop on, and the picked one whatever it is.
fn row_stops<P>(rows: &[Row<P>]) -> impl Iterator<Item = Stop<'_, P>> {
    let can = |row: &&Row<P>| row.picked || row.forbidden.is_none();
    rows.iter().filter(can).map(|row| Stop::Row {
        picks: &row.picks,
        picked: row.picked,
    })
}

impl ModelKeys {
    /// What the keys are on: the list, once what they were on is gone.
    pub(crate) fn spot<P>(&self, open: &OpenModels<'_, P>) -> Spot {
        let is_there = match &self.spot {
            Spot::Older(provider) => {
                let mut folds = open.sections.iter().filter(|each| each.older.is_some());
                folds.any(|each| each.provider == *provider)
            }
            spot => open.spots().contains(spot),
        };
        if is_there {
            self.spot.clone()
        } else {
            Spot::List
        }
    }

    /// Whether a printable key belongs to the search.
    pub(crate) fn writes<P>(&self, open: &OpenModels<'_, P>) -> bool {
        self.spot(open) == Spot::Search
    }

    pub(crate) fn press<P: Clone>(&mut self, key: KeyEvent, open: &OpenModels<'_, P>) -> Step<P> {
        let spot = self.spot(open);
        if spot == Spot::Search {
            match key.code {
                KeyCode::Enter => return Step::TakeFirstMatch,
                KeyCode::Down => return self.leave_search(open),
                KeyCode::Esc if !self.search.is_empty() => {
                    self.search.clear();
                    return Step::Act(PickerAction::Search(String::new()));
                }
                KeyCode::Esc
                | KeyCode::Up
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::PageUp
                | KeyCode::PageDown => {}
                _ => return self.write(|search| search.press(key, None)),
            }
        } else if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Step::Nothing;
        }
        match key.code {
            KeyCode::Esc => Step::Back,
            KeyCode::Enter | KeyCode::Char(' ') => match spot {
                Spot::Older(provider) => Step::Act(PickerAction::FoldOlder(provider)),
                Spot::FollowLatest => Step::FollowLatest,
                Spot::OwnEffort => Step::Act(PickerAction::TakeOwnEffort),
                Spot::LookForNew => Step::Act(PickerAction::LookForNew),
                Spot::List | Spot::Search | Spot::Effort => Step::Done,
            },
            KeyCode::Up if spot == Spot::Search => Step::Nothing,
            KeyCode::Up => self.go(open, Way::Previous),
            KeyCode::Down => self.go(open, Way::Next),
            KeyCode::Home | KeyCode::PageUp => self.go(open, Way::First),
            KeyCode::End | KeyCode::PageDown => self.go(open, Way::Last),
            KeyCode::Left => Step::Act(PickerAction::LowerEffort),
            KeyCode::Right => Step::Act(PickerAction::RaiseEffort),
            KeyCode::Tab => self.walk(open, true),
            KeyCode::BackTab => self.walk(open, false),
            KeyCode::Char('/') if open.search.is_some() => {
                self.spot = Spot::Search;
                Step::Nothing
            }
            KeyCode::Char('r') => Step::Act(PickerAction::LookForNew),
            _ => Step::Nothing,
        }
    }

    /// Writes `raw` in the search, when the keys are there.
    pub(crate) fn paste<P>(&mut self, raw: &str, open: &OpenModels<'_, P>) -> Step<P> {
        if !self.writes(open) {
            return Step::Nothing;
        }
        self.write(|search| {
            search.insert_paste(raw);
            true
        })
    }

    fn write<P>(&mut self, edit: impl FnOnce(&mut TextEditBuffer) -> bool) -> Step<P> {
        let before = self.search.as_str().to_owned();
        if edit(&mut self.search) && self.search.as_str() != before {
            Step::Act(PickerAction::Search(self.search.as_str().to_owned()))
        } else {
            Step::Nothing
        }
    }

    /// Goes down from the search to the picked row, or picks the first one when it is not there.
    fn leave_search<P: Clone>(&mut self, open: &OpenModels<'_, P>) -> Step<P> {
        let mut stops = open.stops().into_iter();
        if stops.any(|stop| matches!(stop, Stop::Row { picked: true, .. })) {
            self.spot = Spot::List;
            return Step::Nothing;
        }
        self.go(open, Way::First)
    }

    /// Goes to another stop of the list, which picks it when it is a model.
    fn go<P: Clone>(&mut self, open: &OpenModels<'_, P>, way: Way) -> Step<P> {
        let stops = open.stops();
        let on_fold = match self.spot(open) {
            Spot::Older(provider) => Some(provider),
            _ => None,
        };
        let is_here = |stop: &Stop<'_, P>| match (stop, &on_fold) {
            (Stop::Older(provider), Some(on)) => *provider == on,
            (Stop::Row { picked, .. }, None) => *picked,
            _ => false,
        };
        let is_row = |stop: &&Stop<'_, P>| matches!(stop, Stop::Row { .. });
        let next = match (stops.iter().position(is_here), way) {
            (None, _) | (_, Way::First) => stops.iter().find(is_row),
            (_, Way::Last) => stops.iter().rfind(is_row),
            (Some(at), Way::Next) => stops.get(at + 1),
            (Some(at), Way::Previous) => at.checked_sub(1).and_then(|at| stops.get(at)),
        };
        match next {
            Some(Stop::Row { picks, .. }) => {
                self.spot = Spot::List;
                Step::Act(PickerAction::Pick((*picks).clone()))
            }
            Some(Stop::Older(provider)) => {
                self.spot = Spot::Older((*provider).clone());
                Step::Nothing
            }
            None => Step::Nothing,
        }
    }

    fn walk<P>(&mut self, open: &OpenModels<'_, P>, forward: bool) -> Step<P> {
        let spots = open.spots();
        let here = match self.spot(open) {
            Spot::Older(_) => Spot::List,
            spot => spot,
        };
        let at = spots.iter().position(|spot| *spot == here).unwrap_or(0);
        let next = if forward {
            at + 1
        } else {
            at + spots.len() - 1
        };
        if let Some(spot) = spots.get(next % spots.len()) {
            self.spot = spot.clone();
        }
        Step::Nothing
    }
}
