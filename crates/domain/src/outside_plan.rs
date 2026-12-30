//! How far a step goes by itself with a file its plan does not name: what a person picks
//! ([`OutsidePlan`]), who picked it ([`OutsidePlanLayers`], [`InForce`]) and what that gives for
//! the files of one request ([`Leeway`]). [`StepScope`] is what a step was given before it asks,
//! and [`OutsideRecord`] what it asked for and was answered.
//!
//! Every place that takes the choice reads and writes the same text: a workflow, a layer of the
//! settings, a command line and the wire. [`OutsidePlan::read`] and its `Display` are the only
//! reader and writer.
//!
//! A file is never judged by one resolved choice. Each one that counts answers for it and the
//! strictest answer stands, so two that ask in some cases ask in the cases of both, and no order
//! of layers can change the outcome. One resolved value has no way to write what two people asked
//! for (`ask_after_files` of one, `go_on_in` of the other), and forgets who asked. A person reads
//! one all the same, [`Together::as_one`], which is only for telling.
//!
//! To add a choice: a variant here, its place in [`Choice`], and its answers in `leeway.rs`. The
//! compiler names the rest.

#[cfg(feature = "full")]
mod leeway;
mod record;
mod request;
#[cfg(feature = "full")]
mod step_scope;
mod together;

use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::breakdown::counted;
use crate::config::ConfigScope;
use crate::id::Seq;
use crate::path_pattern::{is_within, PathPattern};
use crate::yaml::{parse_yaml, SourceSpan, YamlError, YamlNode, YamlValue};

#[cfg(feature = "full")]
pub use leeway::{Leeway, Verdict};
pub use record::{AskedUnder, Asker, OutsideRecord, Requested};
pub use request::{names_that_open, AnsweredBy, OutsideAnswer, OutsideFile, TestWords};
#[cfg(feature = "full")]
pub use step_scope::{
    held_by, is_in_the_scope_of, named_by_a_plan, named_by_a_step, place_holds, untold_by_a_step,
    StepScope,
};
pub use together::Together;

/// Every form the choice is written in, for whoever wrote another.
const FORMS: &str = "`go_on`, `{ ask_in: [migrations/**], ask_after_files: 4 }`, `ask`, \
     `{ go_on_in: [docs/**] }` or `never`";

const KEYS: [&str; 3] = ["ask_in", "ask_after_files", "go_on_in"];

/// What a step does with a file its plan does not name, from loose to strict.
///
/// Not [`AskPolicy`](crate::config::AskPolicy), which says whether a step asks before it decides
/// anything at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OutsidePlan {
    /// Takes it, goes on and says so.
    #[default]
    GoOn,
    /// Goes on, and asks in the cases named.
    AskSome(Cases),
    /// Asks for each, except in the places named.
    Ask { go_on_in: Vec<PathPattern> },
    /// Does without it and says so.
    Never,
}

/// The cases a step asks in. At least one: with none it would be [`OutsidePlan::GoOn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cases {
    ask_in: Vec<PathPattern>,
    ask_after_files: Option<NonZeroU32>,
}

impl Cases {
    #[must_use]
    pub fn new(ask_in: Vec<PathPattern>, ask_after_files: Option<NonZeroU32>) -> Option<Self> {
        (!ask_in.is_empty() || ask_after_files.is_some()).then_some(Self {
            ask_in,
            ask_after_files,
        })
    }

    #[must_use]
    pub fn ask_in(&self) -> &[PathPattern] {
        &self.ask_in
    }

    /// How many files a step takes of its own accord before it asks for the next. Counted for
    /// one step, not for the run.
    #[must_use]
    pub const fn ask_after_files(&self) -> Option<NonZeroU32> {
        self.ask_after_files
    }

    /// `4 files`: the most a step takes of its own accord.
    #[must_use]
    pub fn most_files(&self) -> Option<String> {
        let most = self.ask_after_files?.get();
        Some(counted(most as usize, "file", "files"))
    }
}

/// The option a person picks, without its places. Ordered from loose to strict.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "OutsidePlanChoice")]
pub enum Choice {
    GoOn,
    #[serde(rename = "ask_in_some_cases")]
    AskSome,
    Ask,
    Never,
}

impl Choice {
    pub const ALL: [Self; 4] = [Self::GoOn, Self::AskSome, Self::Ask, Self::Never];

    /// Its name on the wire, and what [`crate::settings::FieldRules::blocked`] lists.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::GoOn => "go_on",
            Self::AskSome => "ask_in_some_cases",
            Self::Ask => "ask",
            Self::Never => "never",
        }
    }

    /// What a person reads.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::GoOn => "Go on and say so",
            Self::AskSome => "Ask first in some cases",
            Self::Ask => "Always ask first",
            Self::Never => "Stay inside the plan",
        }
    }

    /// What it does, under its name.
    #[must_use]
    pub const fn says(self) -> &'static str {
        match self {
            Self::GoOn => {
                "You see it on the step, and again before it ships. Changes to existing tests come \
                 first."
            }
            Self::AskSome => "It goes on in the rest.",
            Self::Ask => "The step waits. Steps that don’t depend on it go on.",
            Self::Never => "The step does without it and says so.",
        }
    }
}

impl OutsidePlan {
    #[must_use]
    pub const fn choice(&self) -> Choice {
        match self {
            Self::GoOn => Choice::GoOn,
            Self::AskSome(_) => Choice::AskSome,
            Self::Ask { .. } => Choice::Ask,
            Self::Never => Choice::Never,
        }
    }

    /// What it does, with the places and the count it carries: `In migrations/**. Past 4 files in
    /// one step. It goes on in the rest.`
    #[must_use]
    pub fn says(&self) -> String {
        let listed = |places: &[PathPattern]| {
            let places: Vec<String> = places.iter().map(ToString::to_string).collect();
            crate::outline::enumeration(&places, "and")
        };
        let mut said = Vec::new();
        match self {
            Self::AskSome(cases) => {
                if !cases.ask_in.is_empty() {
                    said.push(format!("In {}.", listed(&cases.ask_in)));
                }
                let most = cases.most_files();
                said.extend(most.map(|most| format!("Past {most} in one step.")));
            }
            Self::Ask { go_on_in } if !go_on_in.is_empty() => {
                said.push(format!("Except in {}.", listed(go_on_in)));
            }
            Self::GoOn | Self::Ask { .. } | Self::Never => {}
        }
        said.push(self.choice().says().to_owned());
        said.join(" ")
    }

    /// Reads the choice where a person wrote it.
    pub fn read(node: &YamlNode) -> Result<Self, YamlError> {
        match &node.value {
            YamlValue::String(word) => match word.trim() {
                "go_on" => Ok(Self::GoOn),
                "ask" => Ok(Self::Ask {
                    go_on_in: Vec::new(),
                }),
                "never" => Ok(Self::Never),
                other => Err(refused(
                    node.span,
                    &format!("`outside_plan` has no choice `{other}`"),
                )),
            },
            YamlValue::Mapping(_) => Self::read_cases(node),
            YamlValue::Null => Err(refused(node.span, "`outside_plan` is empty")),
            YamlValue::Bool(_) | YamlValue::Int(_) | YamlValue::Sequence(_) => Err(refused(
                node.span,
                "`outside_plan` is one word or the cases between braces",
            )),
        }
    }

    fn read_cases(node: &YamlNode) -> Result<Self, YamlError> {
        let map = node.as_mapping("outside_plan")?;
        if let Some((key, (span, _))) = map.iter().find(|(key, _)| !KEYS.contains(&key.as_str())) {
            return Err(refused(
                *span,
                &format!("`outside_plan` has no key `{key}`"),
            ));
        }
        let places = |key: &str| map.get(key).map(|(_, list)| read_places(key, list));
        let ask_in = places("ask_in").transpose()?;
        let ask_after_files = match map.get("ask_after_files") {
            Some((_, count)) => Some(read_count(count)?),
            None => None,
        };
        if let Some(go_on_in) = places("go_on_in").transpose()? {
            let other = map.iter().find(|(key, _)| *key != "go_on_in");
            return match other {
                Some((key, (span, _))) => Err(refused(
                    *span,
                    &format!(
                        "`go_on_in` asks everywhere but in its places, and `{key}` goes on \
                         everywhere but in its case: keep one of the two"
                    ),
                )),
                None => Ok(Self::Ask { go_on_in }),
            };
        }
        Cases::new(ask_in.unwrap_or_default(), ask_after_files)
            .map(Self::AskSome)
            .ok_or_else(|| refused(node.span, "`outside_plan` names no case to ask in"))
    }

    /// Whether some file this one lets a step take, or ask for, `floor` would answer stricter,
    /// beyond the cases two such choices join. `{ ask_in: … }` is no looser than another
    /// `{ ask_in: … }`, because a step asks in the places of both; a place to go on in is, when
    /// the floor asks there.
    #[must_use]
    pub fn is_looser_than(&self, floor: &Self) -> bool {
        match (self, floor) {
            (Self::Ask { go_on_in }, Self::Ask { go_on_in: floor }) => {
                go_on_in.iter().any(|own| !is_within(own.as_str(), floor))
            }
            _ => self.choice() < floor.choice(),
        }
    }

    /// Whether this one is at least as strict as `other` for every file, whatever a step took.
    fn answers_for(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Never, _) | (_, Self::GoOn) => true,
            (Self::Ask { go_on_in }, Self::AskSome(_)) => go_on_in.is_empty(),
            (Self::Ask { go_on_in: own }, Self::Ask { go_on_in: theirs }) => {
                // A wide place opens no setting of a person's tools, so a narrow one inside it
                // counts by its name.
                let is_told =
                    |place: &PathPattern| own.contains(place) || !is_within(place.as_str(), own);
                !self.is_looser_than(other) && theirs.iter().all(is_told)
            }
            (Self::AskSome(own), Self::AskSome(other)) => {
                let sooner = match (own.ask_after_files, other.ask_after_files) {
                    (_, None) => true,
                    (Some(own), Some(other)) => own <= other,
                    (None, Some(_)) => false,
                };
                let listed = |place: &PathPattern| own.ask_in.contains(place);
                sooner && other.ask_in.iter().all(listed)
            }
            (Self::GoOn | Self::AskSome(_), _) | (Self::Ask { .. }, Self::Never) => false,
        }
    }
}

fn refused(span: SourceSpan, what: &str) -> YamlError {
    let message = format!("{what}. It is {FORMS}");
    YamlError::at("invalid-value", span, message, None)
}

fn read_places(key: &str, node: &YamlNode) -> Result<Vec<PathPattern>, YamlError> {
    let YamlValue::Sequence(items) = &node.value else {
        return Err(refused(
            node.span,
            &format!("`{key}` is a list of places between brackets"),
        ));
    };
    let place = |item: &YamlNode| match &item.value {
        YamlValue::String(written) => {
            PathPattern::parse(written).map_err(|reason| refused(item.span, &reason))
        }
        _ => Err(refused(
            item.span,
            &format!("a place of `{key}` is a path, such as `docs/**`"),
        )),
    };
    items.iter().map(place).collect()
}

fn read_count(node: &YamlNode) -> Result<NonZeroU32, YamlError> {
    let count = match node.value {
        YamlValue::Int(count) => u32::try_from(count).ok().and_then(NonZeroU32::new),
        _ => None,
    };
    count.ok_or_else(|| {
        refused(
            node.span,
            "`ask_after_files` is a count of files, 1 or more",
        )
    })
}

impl FromStr for OutsidePlan {
    type Err = YamlError;

    fn from_str(written: &str) -> Result<Self, YamlError> {
        let node = parse_yaml(written).map_err(|e| {
            let what = format!("`outside_plan` cannot be read: {}", e.message);
            refused(*e.span, &what)
        })?;
        Self::read(&node)
    }
}

/// The shortest text the reader reads back into the same choice.
impl fmt::Display for OutsidePlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |key: &str, places: &[PathPattern]| {
            let places: Vec<_> = places.iter().map(|place| scalar(place.as_str())).collect();
            format!("{key}: [{}]", places.join(", "))
        };
        match self {
            Self::GoOn => f.write_str("go_on"),
            Self::Never => f.write_str("never"),
            Self::Ask { go_on_in } if go_on_in.is_empty() => f.write_str("ask"),
            Self::Ask { go_on_in } => write!(f, "{{ {} }}", list("go_on_in", go_on_in)),
            Self::AskSome(cases) => {
                let places = (!cases.ask_in.is_empty()).then(|| list("ask_in", &cases.ask_in));
                let count = cases
                    .ask_after_files
                    .map(|most| format!("ask_after_files: {most}"));
                let keys: Vec<_> = places.into_iter().chain(count).collect();
                write!(f, "{{ {} }}", keys.join(", "))
            }
        }
    }
}

/// A place as one item of a YAML list: bare when every reader takes it for text, else quoted.
fn scalar(place: &str) -> Cow<'_, str> {
    let word = |c: char| c.is_ascii_alphabetic() || c == '_';
    let bare = place.strip_prefix('.').unwrap_or(place).starts_with(word)
        && place
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '*' | '-'))
        && !matches!(
            place.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "y" | "n" | ".inf" | ".nan"
        );
    if bare {
        Cow::Borrowed(place)
    } else {
        Cow::Owned(serde_json::Value::from(place).to_string())
    }
}

impl Serialize for OutsidePlan {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        let mut map = match self {
            Self::GoOn | Self::Never => return to.collect_str(self),
            Self::Ask { go_on_in } if go_on_in.is_empty() => return to.collect_str(self),
            Self::Ask { .. } | Self::AskSome(_) => to.serialize_map(None)?,
        };
        if let Self::Ask { go_on_in } = self {
            map.serialize_entry("go_on_in", go_on_in)?;
        }
        if let Self::AskSome(cases) = self {
            if !cases.ask_in.is_empty() {
                map.serialize_entry("ask_in", &cases.ask_in)?;
            }
            if let Some(most) = cases.ask_after_files {
                map.serialize_entry("ask_after_files", &most)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OutsidePlan {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let written = serde_json::Value::deserialize(from)?.to_string();
        written
            .parse()
            .map_err(|e: YamlError| serde::de::Error::custom(e.message))
    }
}

impl JsonSchema for OutsidePlan {
    fn schema_name() -> Cow<'static, str> {
        "OutsidePlan".into()
    }

    /// By hand, because no derive says that one of two keys has to be there.
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let places = generator.subschema_for::<Vec<PathPattern>>();
        json_schema!({
            "description": "What a step does with a file its plan does not name: goes on, asks, \
                            does without it, asks in the cases it names, or asks except in the \
                            places it names.",
            "anyOf": [
                { "type": "string", "enum": ["go_on", "ask", "never"] },
                {
                    "type": "object",
                    "properties": {
                        "ask_in": places,
                        "ask_after_files": { "type": "integer", "format": "uint32", "minimum": 1 },
                    },
                    "minProperties": 1,
                    "additionalProperties": false,
                },
                {
                    "type": "object",
                    "properties": { "go_on_in": places },
                    "required": ["go_on_in"],
                    "additionalProperties": false,
                },
            ],
        })
    }
}

/// Whose a choice is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Whose {
    Machine,
    Organization,
    Person,
    Project,
    /// The workflow's `defaults`.
    Workflow,
    /// The step of the workflow.
    Step,
    /// The person who said yes to the plan.
    Approval,
}

impl Whose {
    /// Whether nobody below can loosen what it says.
    const fn is_a_floor(self) -> bool {
        matches!(self, Self::Machine | Self::Organization)
    }
}

/// What each layer of the settings said, kept apart so that a run can tell who said it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutsidePlanLayers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<OutsidePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<OutsidePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<OutsidePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<OutsidePlan>,
}

impl OutsidePlanLayers {
    /// What the layer of `scope` said. What a person gives for one run counts as theirs.
    pub(crate) fn of(scope: ConfigScope, said: OutsidePlan) -> Self {
        let mut layers = Self::default();
        let own = match scope {
            ConfigScope::Shared => return layers,
            ConfigScope::Machine => &mut layers.machine,
            ConfigScope::Organization => &mut layers.organization,
            ConfigScope::Person | ConfigScope::RunFlags => &mut layers.person,
            ConfigScope::Project => &mut layers.project,
        };
        *own = Some(said);
        layers
    }

    /// Adds what other layers said. Each layer is one file, so nobody speaks twice.
    pub(crate) fn join(&mut self, other: &Self) {
        for (own, said) in [
            (&mut self.machine, &other.machine),
            (&mut self.organization, &other.organization),
            (&mut self.person, &other.person),
            (&mut self.project, &other.project),
        ] {
            if said.is_some() {
                own.clone_from(said);
            }
        }
    }

    pub fn said(&self) -> impl Iterator<Item = (Whose, &OutsidePlan)> {
        [
            (Whose::Machine, &self.machine),
            (Whose::Organization, &self.organization),
            (Whose::Person, &self.person),
            (Whose::Project, &self.project),
        ]
        .into_iter()
        .filter_map(|(whose, said)| Some((whose, said.as_ref()?)))
    }

    /// The choices that count, as text, without the ones another answers for every file: what a
    /// person reads as the value in force.
    #[must_use]
    pub fn in_force(&self) -> String {
        let said: Vec<_> = self.said().map(|(_, said)| said).collect();
        // Of two that answer for each other, the first one stays.
        let told = |at: usize, own: &OutsidePlan| {
            let mut others = said.iter().enumerate().filter(|(other, _)| *other != at);
            others.any(|(other, more)| {
                more.answers_for(own) && (other < at || !own.answers_for(more))
            })
        };
        let counts = said.iter().enumerate().filter(|(at, own)| !told(*at, own));
        let texts: Vec<_> = counts.map(|(_, own)| own.to_string()).collect();
        if texts.is_empty() {
            OutsidePlan::default().to_string()
        } else {
            texts.join(" and ")
        }
    }

    /// Why `picked` cannot be picked over what the machine and the organization said, or `None`.
    #[must_use]
    pub fn refusal(&self, picked: &OutsidePlan) -> Option<String> {
        self.floor_over(|floor| picked.is_looser_than(floor))
            .map(|floor| floor.says())
    }

    /// Why no form of an option can be picked, or `None`.
    #[must_use]
    pub fn blocks(&self, option: Choice) -> Option<String> {
        self.floor_over(|floor| option < floor.choice())
            .map(|floor| floor.says())
    }

    /// The strictest one the machine or the organization picked.
    #[must_use]
    pub fn floor(&self) -> Option<Floor<'_>> {
        self.floor_over(|_| true)
    }

    fn floor_over(&self, stands_over: impl Fn(&OutsidePlan) -> bool) -> Option<Floor<'_>> {
        Floor::among(self.said(), stands_over)
    }
}

/// A choice nobody below it can loosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Floor<'a> {
    /// The machine or the organization.
    pub whose: Whose,
    pub picked: &'a OutsidePlan,
}

impl<'a> Floor<'a> {
    /// The strictest of the ones in `said` that `stands_over` takes. The organization's when both
    /// say the same: it is the one a person can write to.
    fn among(
        said: impl Iterator<Item = (Whose, &'a OutsidePlan)>,
        stands_over: impl Fn(&OutsidePlan) -> bool,
    ) -> Option<Self> {
        said.filter(|(whose, _)| whose.is_a_floor())
            .filter(|(_, floor)| stands_over(floor))
            .max_by_key(|(whose, floor)| (floor.choice(), *whose == Whose::Organization))
            .map(|(whose, picked)| Self { whose, picked })
    }

    /// Whether it keeps anything from whoever is below it.
    #[must_use]
    pub fn holds(&self) -> bool {
        *self.picked != OutsidePlan::GoOn
    }

    /// What it is for whoever is below it.
    #[must_use]
    pub fn says(&self) -> String {
        let whose = match self.whose {
            Whose::Machine => "machine",
            _ => "organization",
        };
        let picked = self.picked.choice().label();
        format!("Your {whose} picked “{picked}”. {ONLY_STRICTER}")
    }
}

const ONLY_STRICTER: &str = "Here you can only be stricter.";

/// The choice made with the yes to a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PickedForPlan {
    /// The sequence of the plan's `DocumentAccepted`. A later round of the plan is another one.
    pub plan: Seq,
    pub picked: OutsidePlan,
}

/// Every choice that counts for one step, each with whose it is. With none, a step goes on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InForce(Vec<(Whose, OutsidePlan)>);

impl InForce {
    /// Whoever said yes to the plan chose for it, so their choice takes the place of the
    /// person's, the project's and the workflow's. The machine's and the organization's stay.
    #[must_use]
    pub fn of(
        layers: &OutsidePlanLayers,
        workflow: Option<&OutsidePlan>,
        step: Option<&OutsidePlan>,
        approved: Option<&OutsidePlan>,
    ) -> Self {
        let written = [
            (Whose::Workflow, workflow),
            (Whose::Step, step),
            (Whose::Approval, approved),
        ];
        layers
            .said()
            .chain(
                written
                    .into_iter()
                    .filter_map(|(whose, said)| Some((whose, said?))),
            )
            .filter(|(whose, _)| {
                approved.is_none() || whose.is_a_floor() || *whose == Whose::Approval
            })
            .map(|(whose, said)| (whose, said.clone()))
            .collect()
    }

    pub fn said(&self) -> impl Iterator<Item = (Whose, &OutsidePlan)> {
        self.0.iter().map(|(whose, said)| (*whose, said))
    }

    /// The ones that stand whatever is picked with the yes to a plan.
    fn floors(&self) -> impl Iterator<Item = (Whose, &OutsidePlan)> {
        self.said().filter(|(whose, _)| whose.is_a_floor())
    }

    fn together(&self) -> Together<'_> {
        self.said().map(|(_, said)| said).collect()
    }
}

impl FromIterator<(Whose, OutsidePlan)> for InForce {
    fn from_iter<I: IntoIterator<Item = (Whose, OutsidePlan)>>(said: I) -> Self {
        Self(said.into_iter().collect())
    }
}

#[cfg(test)]
mod tests;
