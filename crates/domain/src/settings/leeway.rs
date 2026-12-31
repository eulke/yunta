//! The control of what a step does outside its plan, for one layer of the settings: whom the layer
//! speaks for, who above or beside it is stricter, and the options with what each says.
//!
//! The names and what they say are those of [`Choice`], the same a person reads where they say yes
//! to a plan. Every other word of the control is here, so a screen adds none. It writes the
//! [`LeewayChoice::value`] of what is picked, or the one its cases make
//! ([`LeewayChoice::value_with`]).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::ConfigScope;
use crate::outside_plan::{Choice, Floor, OutsidePlan, OutsidePlanLayers, Whose};
use crate::path_pattern::PathPattern;

const LOCKED: &str = "Whatever you pick, the plan’s proofs and your project’s judges stay locked, \
                      and a person decides anything that can’t be undone.";

/// What a person reads and picks in one layer. The label of its field is its title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeewaySetting {
    /// `For the runs you start.`
    pub whom: String,
    /// What no option opens.
    pub locked: String,
    /// Who is stricter: `Your organization picked “Always ask first”. Here you can only be
    /// stricter.`, `This project is stricter, and the strictest wins.`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `Set here`, `Not set here`, `From your organization`.
    pub status: String,
    /// The name of what takes out the one set here. Absent when none is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<String>,
    /// From loose to strict. One of them is picked.
    pub options: Vec<LeewayChoice>,
}

/// One option of the control. Not [`LeewayOption`](crate::plan::approval::LeewayOption), which is
/// for one plan and takes no new places.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeewayChoice {
    /// As [`FieldRules::blocked`](super::FieldRules::blocked) names it.
    pub key: String,
    pub name: String,
    /// With the cases of whoever picked it above. The ones of this layer are in its lists.
    pub says: String,
    /// `Default`, beside the name of what a step does when nobody says anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub picked: bool,
    /// Why this layer cannot pick it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    /// What picking it writes. Absent for one that means nothing until it has a case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<OutsidePlan>,
    /// Said at its lists while it has no case, when it needs one. It is not saved then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<String>,
    /// The places it carries, for one that can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub places: Option<LeewayPlaces>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<LeewayFiles>,
}

/// A list of places, one a line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeewayPlaces {
    /// Its key in the value: `ask_in`, `go_on_in`.
    pub key: String,
    /// `In these places`, `Except in these places`.
    pub title: String,
    /// What opens the list while it is empty: `Except in some places`. Absent for a list that is
    /// always there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opens: Option<String>,
    /// The ones set here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub places: Vec<PathPattern>,
    /// What a line with nothing written shows.
    pub example: String,
    /// `Add a place`.
    pub add: String,
    /// The name of what takes a line out.
    pub remove: String,
}

/// A count of files, with the words around it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeewayFiles {
    /// Its key in the value: `ask_after_files`.
    pub key: String,
    /// `Or past`.
    pub before: String,
    /// The one set here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most: Option<u32>,
    /// `files in one step`.
    pub after: String,
}

impl LeewaySetting {
    /// A local reset has no parent file. The first permitted choice is the strictest
    /// floor, since every choice below that floor is blocked.
    pub(super) fn follow_restrictions(&mut self, previous: &Self) {
        self.note.clone_from(&previous.note);
        let mut follow = self.reset.is_none();
        for way in &mut self.options {
            let old = previous.options.iter().find(|other| other.key == way.key);
            way.blocked = old.and_then(|other| other.blocked.clone());
            if self.reset.is_none() {
                way.picked = follow && way.blocked.is_none();
                follow &= !way.picked;
            }
        }
    }

    /// Of the layer of `scope`, which picked `own`. `above` are the choices of the layers it cannot
    /// loosen, and `beside` the one of the layer that counts as much as it does: the project's for a
    /// person, and the person's for a project.
    pub(super) fn of(
        scope: ConfigScope,
        own: Option<&OutsidePlan>,
        above: &OutsidePlanLayers,
        beside: Option<&OutsidePlan>,
    ) -> Self {
        let floor = above.floor();
        let (status, picked) = match (own, floor) {
            (Some(own), _) => ("Set here", own.clone()),
            (None, Some(floor)) if floor.whose == Whose::Machine => {
                ("From your machine", floor.picked.clone())
            }
            (None, Some(floor)) => ("From your organization", floor.picked.clone()),
            (None, None) => ("Not set here", OutsidePlan::default()),
        };
        let stricter = beside.filter(|beside| picked.is_looser_than(beside));
        let stricter = stricter.map(|_| {
            let whose = match scope {
                ConfigScope::Project => "Your personal setting",
                _ => "This project",
            };
            format!("{whose} is stricter, and the strictest wins.")
        });
        let options = Choice::ALL.into_iter().map(|choice| {
            let own = own.filter(|own| own.choice() == choice);
            let picked = Some(&picked).filter(|picked| picked.choice() == choice);
            LeewayChoice::of(choice, own, picked, above.blocks(choice))
        });
        Self {
            whom: whom(scope).to_owned(),
            locked: LOCKED.to_owned(),
            note: floor
                .filter(Floor::holds)
                .map(|floor| floor.says())
                .or(stricter),
            status: status.to_owned(),
            reset: own.map(|_| "Reset".to_owned()),
            options: options.collect(),
        }
    }
}

impl LeewayChoice {
    /// What a layer says that picks it with these cases. `None` while it lacks the case it needs.
    #[must_use]
    pub fn value_with(&self, places: &[impl AsRef<str>], files: Option<Value>) -> Option<Value> {
        let mut cases = serde_json::Map::new();
        if let Some(list) = self.places.as_ref().filter(|_| !places.is_empty()) {
            let places: Vec<&str> = places.iter().map(AsRef::as_ref).collect();
            cases.insert(list.key.clone(), places.into());
        }
        if let Some((count, files)) = self.files.as_ref().zip(files) {
            cases.insert(count.key.clone(), files);
        }
        if !cases.is_empty() {
            return Some(Value::Object(cases));
        }
        // One that needs no case is its own name.
        self.needs.is_none().then(|| self.key.clone().into())
    }

    /// Whether it shows its cases once it is picked. The places of one that goes without them are
    /// offered to a layer that picked it, and not to one that only has it from above.
    #[must_use]
    pub fn shows_cases(&self, is_set_here: bool) -> bool {
        let is_open = self.places.as_ref().is_none_or(|list| list.opens.is_none());
        (self.places.is_some() || self.files.is_some()) && (is_open || is_set_here)
    }

    fn of(
        choice: Choice,
        own: Option<&OutsidePlan>,
        picked: Option<&OutsidePlan>,
        blocked: Option<String>,
    ) -> Self {
        let bare = match choice {
            Choice::GoOn => Some(OutsidePlan::GoOn),
            Choice::AskSome => None,
            Choice::Ask => Some(OutsidePlan::Ask {
                go_on_in: Vec::new(),
            }),
            Choice::Never => Some(OutsidePlan::Never),
        };
        let places = |key: &str, title: &str, opens: Option<&str>, places: &[PathPattern]| {
            Some(LeewayPlaces {
                key: key.to_owned(),
                title: title.to_owned(),
                opens: opens.map(str::to_owned),
                places: places.to_vec(),
                example: "docs/**".to_owned(),
                add: "Add a place".to_owned(),
                remove: "Remove".to_owned(),
            })
        };
        let cases = match own {
            Some(OutsidePlan::AskSome(cases)) => Some(cases),
            _ => None,
        };
        let go_on_in: &[PathPattern] = match own {
            Some(OutsidePlan::Ask { go_on_in }) => go_on_in,
            _ => &[],
        };
        Self {
            key: choice.key().to_owned(),
            name: choice.label().to_owned(),
            says: match picked.filter(|_| own.is_none()) {
                Some(above) => above.says(),
                None => choice.says().to_owned(),
            },
            tag: (choice == OutsidePlan::default().choice()).then(|| "Default".to_owned()),
            picked: picked.is_some(),
            blocked,
            value: own.cloned().or(bare),
            needs: (choice == Choice::AskSome)
                .then(|| "Name a place or a number of files.".to_owned()),
            places: match choice {
                Choice::AskSome => {
                    let ask_in = cases.map_or(&[][..], |cases| cases.ask_in());
                    places("ask_in", "In these places", None, ask_in)
                }
                Choice::Ask => places(
                    "go_on_in",
                    "Except in these places",
                    Some("Except in some places"),
                    go_on_in,
                ),
                Choice::GoOn | Choice::Never => None,
            },
            files: (choice == Choice::AskSome).then(|| LeewayFiles {
                key: "ask_after_files".to_owned(),
                before: "Or past".to_owned(),
                most: cases.and_then(|cases| Some(cases.ask_after_files()?.get())),
                after: "files in one step".to_owned(),
            }),
        }
    }
}

/// Whom the layer of `scope` speaks for.
const fn whom(scope: ConfigScope) -> &'static str {
    match scope {
        ConfigScope::Machine => {
            "For every project on this machine. The others can only be stricter."
        }
        ConfigScope::Shared => "For projects that share these defaults.",
        ConfigScope::Organization => "For every project. The others can only be stricter.",
        ConfigScope::Person | ConfigScope::RunFlags => "For the runs you start.",
        ConfigScope::Project => "For every run of this project.",
    }
}

#[cfg(test)]
mod tests;
