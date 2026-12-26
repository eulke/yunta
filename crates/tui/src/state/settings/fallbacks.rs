//! The keys in the open list of who takes over from a runner.
//!
//! What the list has and what each action does to it is [`yunta_render::runner_settings`]'s. Here
//! is only where the keys are. One cursor walks all of it: the entries, the runners to add,
//! `Another model`, and while that one is open, the search and the models under it. Not a picker,
//! where the arrows pick as they move: a pick here writes an entry, so only `Enter` does it.

use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::id::ProviderId;
use yunta_render::model_picker::{ModelRef, PickerAction, Row};
use yunta_render::runner_settings::{FallbackList, RunnersAction};

use crate::intent::TextEditBuffer;

/// A row of the list where the keys stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    /// An entry, or a runner to add, by its place: the entries come first.
    Runner(usize),
    AnotherModel,
    /// The search over the models.
    Search,
    Model(ModelRef),
    /// The fold of the older versions of a provider.
    Older(ProviderId),
}

/// Where the keys are in the open list, and what the person writes in its search.
#[derive(Debug, Clone)]
pub(crate) struct FallbackKeys {
    on: Stop,
    pub(crate) search: TextEditBuffer,
}

impl Default for FallbackKeys {
    fn default() -> Self {
        Self {
            on: Stop::Runner(0),
            search: TextEditBuffer::default(),
        }
    }
}

/// The rows a person can stop on, from the top.
fn stops(list: &FallbackList) -> Vec<Stop> {
    let runners = 0..list.entries.len() + list.others.len();
    let mut stops: Vec<Stop> = runners.map(Stop::Runner).collect();
    stops.push(Stop::AnotherModel);
    let Some(models) = &list.models else {
        return stops;
    };
    let can = |rows: &[Row]| -> Vec<Stop> {
        let rows = rows.iter().filter(|row| row.forbidden.is_none());
        rows.map(|row| Stop::Model(row.picks.clone())).collect()
    };
    stops.push(Stop::Search);
    for section in &models.sections {
        stops.extend(can(&section.rows));
        if let Some(older) = &section.older {
            stops.push(Stop::Older(section.provider.clone()));
            stops.extend(can(&older.rows));
        }
    }
    stops
}

impl FallbackKeys {
    /// What the keys are on: the nearest row, once the one they were on is gone.
    pub(crate) fn on(&self, list: &FallbackList) -> Stop {
        if stops(list).contains(&self.on) {
            return self.on.clone();
        }
        let last = (list.entries.len() + list.others.len()).checked_sub(1);
        match (&self.on, last) {
            (Stop::Runner(_), Some(last)) => Stop::Runner(last),
            _ => Stop::AnotherModel,
        }
    }

    /// Goes to the last entry, which is where one that was just added is.
    pub(super) fn go_to_added(&mut self, list: &FallbackList) {
        self.on = Stop::Runner(list.entries.len().saturating_sub(1));
    }

    /// Whether a printable key belongs to the search.
    pub(crate) fn writes(&self, list: &FallbackList) -> bool {
        self.on(list) == Stop::Search
    }

    pub(super) fn press(&mut self, key: KeyEvent, list: &FallbackList) -> Option<RunnersAction> {
        let on = self.on(list);
        if on == Stop::Search {
            match key.code {
                KeyCode::Esc if !self.search.is_empty() => {
                    return self.write(|search| {
                        search.clear();
                        true
                    });
                }
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::PageUp
                | KeyCode::PageDown => {}
                _ => return self.write(|search| search.press(key, None)),
            }
        }
        if let Some(action) = self.move_entry(key, &on, list) {
            return Some(action);
        }
        match key.code {
            KeyCode::Esc => Some(self.go_back(&on, list)),
            KeyCode::Enter | KeyCode::Char(' ' | '+') => self.take(key, on, list),
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.walk(&on, list, |at| at.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.walk(&on, list, |at| at.saturating_add(1))
            }
            KeyCode::Home | KeyCode::PageUp => self.walk(&on, list, |_| 0),
            KeyCode::End | KeyCode::PageDown => self.walk(&on, list, |_| usize::MAX),
            KeyCode::Char('/') if list.models.is_some() => {
                self.on = Stop::Search;
                None
            }
            KeyCode::Char('r') if list.models.is_some() => {
                Some(RunnersAction::FallbackModels(PickerAction::LookForNew))
            }
            KeyCode::Char('x') | KeyCode::Delete => match on {
                Stop::Runner(at) if at < list.entries.len() => {
                    Some(RunnersAction::RemoveFallback(at))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Writes `raw` in the search, when the keys are there.
    pub(super) fn paste(&mut self, raw: &str, list: &FallbackList) -> Option<RunnersAction> {
        if !self.writes(list) {
            return None;
        }
        self.write(|search| {
            search.insert_paste(raw);
            true
        })
    }

    fn write(&mut self, edit: impl FnOnce(&mut TextEditBuffer) -> bool) -> Option<RunnersAction> {
        let before = self.search.as_str().to_owned();
        let changed = edit(&mut self.search) && self.search.as_str() != before;
        let text = self.search.as_str().to_owned();
        changed.then_some(RunnersAction::FallbackModels(PickerAction::Search(text)))
    }

    fn walk(
        &mut self,
        on: &Stop,
        list: &FallbackList,
        to: impl Fn(usize) -> usize,
    ) -> Option<RunnersAction> {
        let stops = stops(list);
        let at = stops.iter().position(|stop| stop == on).unwrap_or(0);
        let next = to(at).min(stops.len() - 1);
        self.on = stops.into_iter().nth(next).unwrap_or(Stop::AnotherModel);
        None
    }

    /// Moves the entry the keys are on, and the keys with it. `None` for a key that moves nothing.
    fn move_entry(
        &mut self,
        key: KeyEvent,
        on: &Stop,
        list: &FallbackList,
    ) -> Option<RunnersAction> {
        let last = list.entries.len().checked_sub(1)?;
        let at = match on {
            Stop::Runner(at) if *at <= last && list.moves => *at,
            _ => return None,
        };
        let shifted = key.modifiers.contains(KeyModifiers::SHIFT);
        let (to, action) = match key.code {
            KeyCode::Up if shifted => (at.saturating_sub(1), RunnersAction::MoveFallbackUp(at)),
            KeyCode::Down if shifted => ((at + 1).min(last), RunnersAction::MoveFallbackDown(at)),
            KeyCode::Left => (at.saturating_sub(1), RunnersAction::MoveFallbackUp(at)),
            KeyCode::Right => ((at + 1).min(last), RunnersAction::MoveFallbackDown(at)),
            _ => return None,
        };
        self.on = Stop::Runner(to);
        Some(action)
    }

    /// One level back: out of the models, or out of the list.
    fn go_back(&mut self, on: &Stop, list: &FallbackList) -> RunnersAction {
        if list.models.is_none() {
            return RunnersAction::Close;
        }
        if !matches!(on, Stop::Runner(_)) {
            self.on = Stop::AnotherModel;
        }
        RunnersAction::AnotherModel
    }

    /// Enter, and the keys that add, on the row the keys are on.
    fn take(&mut self, key: KeyEvent, on: Stop, list: &FallbackList) -> Option<RunnersAction> {
        match on {
            Stop::Runner(at) => {
                let other = at.checked_sub(list.entries.len());
                let other = other.and_then(|at| list.others.get(at));
                match other {
                    Some(other) => Some(RunnersAction::AddFallback(other.name.clone())),
                    None => (key.code != KeyCode::Char('+')).then_some(RunnersAction::Close),
                }
            }
            Stop::AnotherModel => {
                self.on = Stop::AnotherModel;
                self.search.clear();
                Some(RunnersAction::AnotherModel)
            }
            Stop::Search => Some(RunnersAction::FallbackModels(PickerAction::TakeFirstMatch)),
            Stop::Model(model) => Some(RunnersAction::FallbackModels(PickerAction::Pick(model))),
            Stop::Older(provider) => Some(RunnersAction::FallbackModels(PickerAction::FoldOlder(
                provider,
            ))),
        }
    }
}
