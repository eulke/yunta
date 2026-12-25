//! The model picker as a person finds it in the window. New run, a stopped run and Settings open
//! the same panel, so what a script states of a picker is read and done here for all of them.

use yunta_testkit::model_picker::{ShownDock, ShownFold, ShownRow, ShownSection};

use super::*;

/// How far one turn of the wheel scrolls: less than the list shows, so no row is passed over.
const WHEEL: f32 = 60.;

/// The heading that stays at the top of the list, with room to spare for the row under it.
const HEADING: f32 = 40.;

/// Whether `at` is a model of `provider`.
fn is_model(at: &Painted, provider: &str) -> bool {
    let of = at.id.strip_prefix("model-");
    let place = of.and_then(|of| of.strip_prefix(provider)?.strip_prefix('-'));
    at.role == "RadioButton" && place.is_some_and(|place| place.parse::<usize>().is_ok())
}

pub(super) fn some(words: &str) -> Option<String> {
    (!words.is_empty()).then(|| words.to_string())
}

impl Desk {
    pub(super) fn shows_models(&mut self) -> bool {
        self.find("model-list").is_some()
    }

    /// The providers with their models, and the IDs of the rows in the order they are painted.
    fn models(&mut self) -> (Vec<ShownSection>, Vec<(String, String, String)>) {
        let painted = self.painted();
        let mut sections: Vec<ShownSection> = Vec::new();
        let mut rows = Vec::new();
        let mut provider = String::new();
        for at in &painted {
            if let Some(id) = at.id.strip_prefix("model-provider-") {
                provider = id.to_string();
                sections.push(ShownSection {
                    provider: at.label.clone(),
                    status: some(&at.description),
                    ..ShownSection::default()
                });
                continue;
            }
            let Some(section) = sections.last_mut() else {
                continue;
            };
            if at.id == format!("model-refused-{provider}") {
                section.refused = Some(at.says().to_string());
            }
            if at.id == format!("model-older-{provider}") {
                section.older = Some(ShownFold {
                    label: at.label.clone(),
                    rows: Vec::new(),
                });
            }
            if !is_model(at, &provider) {
                continue;
            }
            rows.push((
                section.provider.clone(),
                at.label.clone(),
                at.id.to_string(),
            ));
            let why = format!("{}-why", at.id);
            let forbidden = painted.iter().find(|of| of.id == why);
            let forbidden = forbidden.map(|of| of.says().to_string());
            // Someone who does not see the row hears its tag and then why it is off.
            let said = at.description.as_str();
            let tag = match &forbidden {
                Some(why) => {
                    let tag = said.strip_suffix(why.as_str());
                    let tag = tag.expect("the row says why it cannot be picked");
                    tag.strip_suffix(". ").unwrap_or(tag)
                }
                None => said,
            };
            let row = ShownRow {
                label: at.label.clone(),
                tag: some(tag),
                picked: at.on,
                forbidden,
            };
            match &mut section.older {
                Some(older) => older.rows.push(row),
                None => section.rows.push(row),
            }
        }
        (sections, rows)
    }

    pub(super) fn sections(&mut self) -> Vec<ShownSection> {
        self.models().0
    }

    pub(super) fn no_match(&mut self) -> Option<String> {
        self.find("model-no-match").map(|at| at.says().to_string())
    }

    /// The provider and the name of every model picked.
    pub(super) fn picked_models(&mut self) -> Vec<(String, String)> {
        let sections = self.sections().into_iter();
        let picked = sections.flat_map(|section| {
            let older = section.older.map(|older| older.rows).unwrap_or_default();
            let rows = section.rows.into_iter().chain(older);
            let picked = rows.filter(|row| row.picked);
            let of = section.provider;
            picked
                .map(|row| (of.clone(), row.label))
                .collect::<Vec<_>>()
        });
        picked.collect()
    }

    pub(super) fn dock(&mut self) -> ShownDock {
        let painted = self.painted();
        let says = |id: &str| {
            let at = painted.iter().find(|at| at.id == id)?;
            Some(at.says().to_string())
        };
        let levels = painted
            .iter()
            .filter(|at| at.role == "RadioButton" && at.id.starts_with("model-effort-"));
        ShownDock {
            about: says("model-about").expect("the picker says what the model is for"),
            level: (levels.clone()).find(|at| at.on).map(|at| at.label.clone()),
            levels: levels.map(|at| at.label.clone()).collect(),
            note: says("model-effort-note").or_else(|| says("model-no-effort")),
            action: says("model-effort-own"),
        }
    }

    /// Scrolls the list until `id` is in sight, under the heading that stays.
    pub(super) fn reveal(&mut self, id: &str) {
        for _ in 0..80 {
            let list = self.bounds("model-list").expect("the picker is open");
            let at = self.bounds(id);
            let at = at.unwrap_or_else(|| panic!("`{id}` is not in the list"));
            let up = at.top() < list.top() + px(HEADING);
            let down = at.bottom() > list.bottom();
            if !up && !down {
                return;
            }
            let turn = if up { WHEEL } else { -WHEEL };
            self.cx.simulate_event(gpui::ScrollEvent {
                position: list.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(turn))),
                ..gpui::ScrollEvent::default()
            });
            self.settle();
            if up && self.bounds(id) == Some(at) {
                // The list is at its top.
                return;
            }
        }
        panic!("`{id}` never came in sight");
    }

    /// The row that reads `model` under `provider`.
    pub(super) fn model_row(&mut self, provider: &str, model: &str) -> String {
        let (_, rows) = self.models();
        let mut found = rows
            .iter()
            .filter(|(of, reads, _)| of == provider && reads == model);
        let row = found.next();
        let row = row.unwrap_or_else(|| panic!("no `{model}` of `{provider}` in {rows:?}"));
        row.2.clone()
    }

    pub(super) fn pick_model(&mut self, provider: &str, model: &str) {
        let row = self.model_row(provider, model);
        self.reveal(&row);
        self.click(&row);
    }

    pub(super) fn fold_older(&mut self, provider: &str) {
        let painted = self.painted().into_iter();
        let mut headings = painted.filter(|at| at.id.starts_with("model-provider-"));
        let heading = headings.find(|at| at.label == provider);
        let heading = heading.unwrap_or_else(|| panic!("the picker has no `{provider}`"));
        let fold = heading.id.replace("model-provider-", "model-older-");
        self.reveal(&fold);
        self.click(&fold);
    }

    /// Goes to the models with Tab, or to the effort levels.
    fn tab_to(&mut self, effort: bool) {
        for _ in 0..12 {
            let at = self.focused();
            if at.role == "RadioButton" && at.id.starts_with("model-effort-") == effort {
                return;
            }
            self.press("tab");
        }
        panic!("Tab never gets there");
    }

    pub(super) fn step_model(&mut self, key: &str) {
        self.tab_to(false);
        self.press(key);
        assert!(self.focused().on, "the focus goes with the pick");
    }

    pub(super) fn step_effort(&mut self, key: &str) {
        self.tab_to(true);
        self.press(key);
        assert!(self.focused().on, "the focus goes with the level");
    }

    pub(super) fn search_models(&mut self, text: &str) {
        self.click("model-search");
        self.press(&primary("a"));
        self.press("backspace");
        if !text.is_empty() {
            self.cx.simulate_input(text);
            self.settle();
        }
    }

    pub(super) fn enter_in_search(&mut self) {
        self.click("model-search");
        self.press("enter");
    }

    pub(super) fn take_effort(&mut self, level: &str) {
        let painted = self.painted().into_iter();
        let mut levels = painted.filter(|at| at.id.starts_with("model-effort-"));
        let found = levels.find(|at| at.role == "RadioButton" && at.label == level);
        let found = found.unwrap_or_else(|| panic!("the model has no `{level}`"));
        self.click(&found.id);
        assert!(self.at(&found.id).on, "the level shows at once");
    }

    /// Goes one level back until no picker is open.
    pub(super) fn close_models(&mut self) {
        while self.shows_models() || self.find("new-run-picker").is_some() {
            let before = self.painted();
            self.press("escape");
            assert_ne!(before, self.painted(), "Escape goes back");
        }
    }
}
