//! The open control of what a step does outside its plan: where the keys are in it, and what is not
//! a value of the layer yet.
//!
//! The daemon words the control and says what is picked ([`LeewaySetting`]). A pick becomes an edit
//! of the draft like any other. Two things have no value to be, so they stay here: the option that
//! lacks the case it needs ([`LeewayDraft::lacks`]), and the cases of the options a person went
//! through, which come back with them.
//!
//! The arrows go over an option without picking it, as in the list of who takes over from an agent profile
//! and not as in the picker of models: a pick here says what every run of the layer does, so a
//! person reads the options first and `Enter` picks one.

use std::collections::BTreeMap;

use serde_json::Value;
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::path_pattern::PathPattern;
use yunta_domain::settings::{ConfigEdit, LeewayChoice, LeewaySetting};

use super::super::{SettingsScope, TuiApp};
use super::{Edit, Edited, Fields};
use crate::intent::TextEditBuffer;

/// A line of the control where the keys stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// An option, by its place.
    Way(usize),
    /// A place of the option picked.
    Place(usize),
    /// The line under them, where another one is written.
    AddPlace,
    /// How many files.
    Files,
}

/// Where the keys are, and what the person writes there.
#[derive(Debug, Clone)]
pub(crate) struct LeewayKeys {
    on: Stop,
    writes: Option<TextEditBuffer>,
    /// Why what they wrote is no value.
    pub(crate) refused: Option<String>,
}

/// What a person did with the control that the layer does not hold.
#[derive(Debug, Clone, Default)]
pub(crate) struct LeewayDraft {
    /// The key of the option they picked, while it lacks the case it needs. The layer keeps what
    /// it had, and is not saved like that.
    lacks: Option<String>,
    /// The cases of the options they went through, by the key of the option.
    kept: BTreeMap<String, Cases>,
}

/// The cases of one option.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Cases {
    places: Vec<PathPattern>,
    files: Option<u32>,
}

/// The control of one layer as it stands, for the keys and for whoever paints it.
#[derive(Debug, Clone)]
pub(crate) struct LeewayView {
    /// What it is about.
    pub(crate) label: String,
    path: Vec<String>,
    /// What the daemon says, with the option a person picked last as the one picked.
    pub(crate) setting: LeewaySetting,
    /// The option picked lacks the case it needs.
    pub(crate) lacks: bool,
}

/// What a key does to the setting.
enum Act {
    Close,
    /// Picks the option at this place.
    Pick(usize),
    /// Gives the option picked these cases.
    Give(Cases),
    Reset,
}

impl Cases {
    fn of(way: &LeewayChoice) -> Self {
        Self {
            places: way.places.iter().flat_map(|it| it.places.clone()).collect(),
            files: way.files.as_ref().and_then(|files| files.most),
        }
    }

    const fn is_empty(&self) -> bool {
        self.places.is_empty() && self.files.is_none()
    }
}

impl LeewayView {
    /// The place of the option picked. None while nobody knows what the other layers say.
    pub(crate) fn picked(&self) -> Option<usize> {
        self.setting.options.iter().position(|way| way.picked)
    }

    pub(crate) fn way(&self) -> Option<&LeewayChoice> {
        self.setting.options.iter().find(|way| way.picked)
    }

    /// The key of the setting in the file of the layer.
    pub(crate) fn path(&self) -> String {
        self.path.join(".")
    }

    /// Whether this layer says something, saved or not.
    pub(crate) const fn is_set_here(&self) -> bool {
        self.lacks || self.setting.reset.is_some()
    }

    /// The option picked, when it has cases to show.
    pub(crate) fn with_cases(&self) -> Option<&LeewayChoice> {
        let is_set_here = self.is_set_here();
        self.way().filter(|way| way.shows_cases(is_set_here))
    }

    /// The lines the keys stop at, from the top.
    pub(crate) fn stops(&self) -> Vec<Stop> {
        let cases = self.with_cases();
        let mut stops = Vec::new();
        for (at, way) in self.setting.options.iter().enumerate() {
            stops.push(Stop::Way(at));
            let Some(way) = cases.filter(|_| way.picked) else {
                continue;
            };
            if let Some(list) = &way.places {
                stops.extend((0..list.places.len()).map(Stop::Place));
                stops.push(Stop::AddPlace);
            }
            stops.extend(way.files.iter().map(|_| Stop::Files));
        }
        stops
    }

    fn places(&self) -> &[PathPattern] {
        let list = self.way().and_then(|way| way.places.as_ref());
        list.map_or(&[], |list| list.places.as_slice())
    }

    fn files(&self) -> Option<u32> {
        self.way()?.files.as_ref()?.most
    }
}

impl LeewayKeys {
    pub(crate) fn at(on: Stop) -> Self {
        Self {
            on,
            writes: None,
            refused: None,
        }
    }

    /// What the keys are on: the nearest line, once the one they were on is gone.
    pub(crate) fn on(&self, view: &LeewayView) -> Stop {
        let stops = view.stops();
        if stops.contains(&self.on) {
            return self.on;
        }
        let nearest = match self.on {
            Stop::Place(_) => (view.places().len().checked_sub(1)).map(Stop::Place),
            _ => None,
        };
        let nearest = nearest.filter(|on| stops.contains(on));
        nearest.unwrap_or(Stop::Way(view.picked().unwrap_or(0)))
    }

    /// The text being written, on the line the keys are on.
    pub(crate) const fn writes(&self) -> Option<&TextEditBuffer> {
        self.writes.as_ref()
    }

    /// What `Enter` does there, or `None` when it does nothing.
    pub(crate) fn enter(&self, view: &LeewayView) -> Option<&'static str> {
        match self.on(view) {
            _ if self.writes.is_some() => Some("keep"),
            Stop::Way(at) => {
                let way = view.setting.options.get(at)?;
                (!way.picked && way.blocked.is_none()).then_some("set")
            }
            Stop::Place(_) | Stop::Files => Some("edit"),
            Stop::AddPlace => Some("add"),
        }
    }

    /// Whether `x` takes out what the keys are on.
    pub(crate) fn removes(&self, view: &LeewayView) -> bool {
        match self.on(view) {
            Stop::Place(_) => true,
            Stop::Files => view.files().is_some(),
            Stop::Way(_) | Stop::AddPlace => false,
        }
    }

    /// Writes `raw` in the line being written. A count takes its digits alone, as from the keys.
    pub(super) fn paste(&mut self, raw: &str) {
        let Some(text) = &mut self.writes else {
            return;
        };
        if self.on == Stop::Files {
            let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
            text.insert_paste(&digits);
        } else {
            text.insert_paste(raw);
        }
    }

    fn write(&mut self, on: Stop, view: &LeewayView) {
        let text = match on {
            Stop::Place(at) => view.places().get(at).map(ToString::to_string),
            Stop::Files => view.files().map(|most| most.to_string()),
            Stop::Way(_) | Stop::AddPlace => None,
        };
        self.on = on;
        self.writes = Some(TextEditBuffer::from_text(text.unwrap_or_default()));
    }

    fn press(&mut self, key: KeyEvent, view: &LeewayView) -> Option<Act> {
        self.refused = None;
        self.on = self.on(view);
        if let Some(text) = &mut self.writes {
            match key.code {
                KeyCode::Esc => self.writes = None,
                KeyCode::Enter => return self.keep(view),
                // A count takes digits alone.
                KeyCode::Char(letter)
                    if self.on == Stop::Files
                        && !letter.is_ascii_digit()
                        && !key.modifiers.contains(KeyModifiers::CONTROL) => {}
                _ => {
                    text.press(key, None);
                }
            }
            return None;
        }
        match key.code {
            KeyCode::Esc => return Some(Act::Close),
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.walk(view, |at| at.saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.walk(view, |at| at.saturating_add(1));
            }
            KeyCode::Home | KeyCode::PageUp => self.walk(view, |_| 0),
            KeyCode::End | KeyCode::PageDown => self.walk(view, |_| usize::MAX),
            KeyCode::Enter | KeyCode::Char(' ') => match self.on {
                Stop::Way(at) => return self.enter(view).map(|_| Act::Pick(at)),
                on => self.write(on, view),
            },
            KeyCode::Char('e') if view.with_cases().is_some() => {
                if view.places().is_empty() {
                    self.write(Stop::AddPlace, view);
                } else {
                    self.on = Stop::Place(0);
                }
            }
            KeyCode::Char('x') | KeyCode::Delete if self.removes(view) => {
                return Some(Act::Give(self.without(view)));
            }
            KeyCode::Char('r') if view.is_set_here() => return Some(Act::Reset),
            _ => {}
        }
        None
    }

    fn walk(&mut self, view: &LeewayView, to: impl Fn(usize) -> usize) {
        let stops = view.stops();
        let at = stops.iter().position(|stop| *stop == self.on).unwrap_or(0);
        let last = stops.len().saturating_sub(1);
        self.on = stops.get(to(at).min(last)).copied().unwrap_or(self.on);
    }

    /// The cases without the one the keys are on.
    fn without(&self, view: &LeewayView) -> Cases {
        let mut cases = view.way().map(Cases::of).unwrap_or_default();
        match self.on {
            Stop::Place(at) if at < cases.places.len() => {
                cases.places.remove(at);
            }
            Stop::Files => cases.files = None,
            Stop::Place(_) | Stop::Way(_) | Stop::AddPlace => {}
        }
        cases
    }

    /// The cases with what the person wrote among them. A line left empty is no case, so it is
    /// taken out.
    fn keep(&mut self, view: &LeewayView) -> Option<Act> {
        let text = self.writes.as_ref().map(|text| text.as_str().trim());
        let text = text.unwrap_or_default().to_owned();
        if text.is_empty() {
            self.writes = None;
            return self.removes(view).then(|| Act::Give(self.without(view)));
        }
        let mut cases = view.way().map(Cases::of).unwrap_or_default();
        let kept = match self.on {
            Stop::Files => files_of(&text).map(|most| cases.files = Some(most)),
            on => PathPattern::parse(&text).map(|place| {
                let mut others = cases.places.iter().enumerate();
                let again = others.any(|(at, held)| *held == place && on != Stop::Place(at));
                match on {
                    // The same place twice says nothing more.
                    Stop::Place(at) if again && at < cases.places.len() => {
                        cases.places.remove(at);
                    }
                    _ if again => {}
                    Stop::Place(at) if at < cases.places.len() => {
                        cases.places.splice(at..=at, [place]);
                    }
                    _ => cases.places.push(place),
                }
            }),
        };
        match kept {
            Ok(()) => {
                self.writes = None;
                Some(Act::Give(cases))
            }
            Err(why) => {
                self.refused = Some(why);
                None
            }
        }
    }
}

/// A count of files, of one or more.
fn files_of(text: &str) -> Result<u32, String> {
    match text.parse::<u32>() {
        Ok(0) => Err("Enter at least 1.".to_owned()),
        Ok(most) => Ok(most),
        Err(_) => Err(format!("Enter at most {}.", u32::MAX)),
    }
}

impl Fields {
    /// The control of what a step does outside its plan, when `form` holds one. Until the daemon
    /// says what the other layers have, a layer with nothing set knows of no option picked.
    pub(crate) fn leeway(&self) -> Option<LeewayView> {
        let form = self.form.as_ref()?;
        let field = form.fields.iter().find(|field| field.leeway.is_some())?;
        let mut setting = field.leeway.clone()?;
        let lacks = self.leeway.lacks.as_ref();
        if let Some(lacks) = lacks {
            for way in &mut setting.options {
                way.picked = way.key == *lacks;
                if way.picked {
                    way.places.iter_mut().for_each(|it| it.places.clear());
                    way.files.iter_mut().for_each(|it| it.most = None);
                }
            }
        } else if form.catalog.is_none() && field.effective.is_none() && setting.reset.is_none() {
            setting
                .options
                .iter_mut()
                .for_each(|way| way.picked = false);
            setting.status.clear();
        }
        Some(LeewayView {
            label: field.label.clone(),
            path: field.path.clone(),
            setting,
            lacks: lacks.is_some(),
        })
    }
}

impl TuiApp {
    /// Opens the control on the option that is picked.
    pub(super) fn open_leeway(&mut self) {
        let fields = &self.config_state(self.settings_scope).fields;
        let picked = fields.leeway().and_then(|view| view.picked());
        let keys = LeewayKeys::at(Stop::Way(picked.unwrap_or(0)));
        self.open_setting(Edit::Leeway(keys), String::new());
    }

    pub(super) fn leeway_key(&mut self, key: KeyEvent, mut keys: LeewayKeys) -> Edited {
        let scope = self.settings_scope;
        let Some(view) = self.config_state(scope).fields.leeway() else {
            self.close_setting();
            return Ok(Vec::new());
        };
        let act = keys.press(key, &view);
        let done = match act {
            None => Ok(Vec::new()),
            Some(Act::Close) => {
                self.close_setting();
                return Ok(Vec::new());
            }
            Some(Act::Reset) => self.reset_leeway(&view),
            Some(Act::Pick(at)) => self.pick_leeway(&view, at, &mut keys),
            Some(Act::Give(cases)) => match view.way() {
                Some(way) => self.write_leeway(&view, way, &cases),
                None => Ok(Vec::new()),
            },
        };
        // An edit closes what made it. This one stays, for the places that go with a pick.
        let effects = done.unwrap_or_else(|why| {
            keys.refused = Some(why);
            Vec::new()
        });
        self.editing_settings = true;
        self.editing_field = Some(Edit::Leeway(keys));
        Ok(effects)
    }

    /// Leaves the layer with nothing of its own to say, the option that lacks its case included.
    pub(super) fn reset_leeway(&mut self, view: &LeewayView) -> Edited {
        self.leeway_mut(self.settings_scope).lacks = None;
        if view.setting.reset.is_none() {
            return Ok(Vec::new());
        }
        let path = view.path.clone();
        self.apply_setting(ConfigEdit::Unset { path })
    }

    fn leeway_mut(&mut self, scope: SettingsScope) -> &mut LeewayDraft {
        &mut self.config_state_mut(scope).fields.leeway
    }

    /// Picks the option at `at` with the cases it had, and goes on to its first case when it has
    /// none and needs one.
    fn pick_leeway(&mut self, view: &LeewayView, at: usize, keys: &mut LeewayKeys) -> Edited {
        let Some(way) = view.setting.options.get(at) else {
            return Ok(Vec::new());
        };
        let draft = self.leeway_mut(self.settings_scope);
        if let Some(left) = view.way() {
            draft.kept.insert(left.key.clone(), Cases::of(left));
        }
        let kept = draft.kept.get(&way.key).cloned();
        let cases = kept.unwrap_or_else(|| Cases::of(way));
        let effects = self.write_leeway(view, way, &cases)?;
        if way.needs.is_some() && cases.is_empty() {
            *keys = LeewayKeys::at(Stop::AddPlace);
            keys.writes = Some(TextEditBuffer::new());
        }
        Ok(effects)
    }

    fn write_leeway(&mut self, view: &LeewayView, way: &LeewayChoice, cases: &Cases) -> Edited {
        let scope = self.settings_scope;
        let files = cases.files.map(Value::from);
        let Some(value) = way.value_with(&cases.places, files) else {
            self.leeway_mut(scope).lacks = Some(way.key.clone());
            return Ok(Vec::new());
        };
        let path = view.path.clone();
        let effects = self.apply_setting(ConfigEdit::Set { path, value })?;
        self.leeway_mut(scope).lacks = None;
        Ok(effects)
    }

    /// Why the layer on display is not saved: the option a person picked lacks a case. The cursor
    /// goes to it.
    pub(crate) fn leeway_lacks(&mut self) -> Option<String> {
        let fields = &mut self.config_state_mut(self.settings_scope).fields;
        let view = fields.leeway().filter(|view| view.lacks)?;
        let needs = view.way()?.needs.clone()?;
        fields.focus(&view.path);
        Some(format!("{}: {needs}", view.label))
    }
}
