//! The one drawing a plan can have, as the numbers it is made of.
//!
//! What changes picks the drawing, not the trade: one word ([`Drawing::Words`]), a screen, the
//! parts of a thing, moments that share one place, tries over a stretch of time, dates, places,
//! amounts, who does what for a goal, what each answer leads to. When none of them tells it, an
//! [`Image`] does.
//!
//! An agent never writes a position or a size. The daemon computes both, so that every screen
//! draws the same.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::written::{Amount, Degrees};
use crate::id::TaskId;

/// A drawing, with the conclusion it shows as its title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Picture {
    /// What the reader should see in it: `10 tries today, 38 after`.
    pub title: String,
    /// What the drawing leaves out, in one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub draw: Drawing,
}

/// The drawings a plan can have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Drawing {
    /// A text that changes.
    Words(Words),
    /// What somebody sees on a screen, today and after.
    Screens(Screens),
    /// The parts something goes through, in order.
    Parts(Parts),
    /// The same places in the moments of a move.
    Stages(Stages),
    /// What happens along a stretch of time, today and after.
    Lanes(Lanes),
    /// The steps over their dates.
    Calendar(Calendar),
    /// Places on a map, day by day.
    Route(Route),
    /// Amounts that go up or down.
    Amounts(Amounts),
    /// A goal, what has to be true for it, and who does what.
    Tree(Tree),
    /// A question and what each answer leads to.
    Fork(Fork),
    /// What none of the others can tell.
    Image(Image),
}

impl Drawing {
    /// The name its author writes in `kind`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Words(_) => "words",
            Self::Screens(_) => "screens",
            Self::Parts(_) => "parts",
            Self::Stages(_) => "stages",
            Self::Lanes(_) => "lanes",
            Self::Calendar(_) => "calendar",
            Self::Route(_) => "route",
            Self::Amounts(_) => "amounts",
            Self::Tree(_) => "tree",
            Self::Fork(_) => "fork",
            Self::Image(_) => "image",
        }
    }
}

/// It says nothing of its own: the plan has the steps and their dates. A type with no fields, and
/// not a variant with nothing in it, because `serde` takes any field there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Calendar {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Words {
    pub was: String,
    pub now: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Screens {
    /// Absent when there is no such screen today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<Screen>,
    /// The screen after, once for each case a person can find it in. The first is the usual one.
    pub after: Vec<ScreenCase>,
}

/// A screen in one of the cases it can be in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenCase {
    /// `the file is ready`, `it fails`.
    pub when: String,
    pub screen: Screen,
}

/// What a screen shows, from top to bottom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Screen {
    pub name: String,
    pub items: Vec<ScreenItem>,
}

/// One line of a screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenItem {
    pub is: ScreenItemKind,
    /// What it says. A row of a table has one text for each cell, and the others have one.
    pub says: Vec<String>,
    /// The step that puts it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<TaskId>,
}

/// What a line of a screen is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScreenItemKind {
    Text,
    Button,
    /// Somewhere to write or to choose: what it asks and what it holds.
    Field,
    Link,
    Row,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Parts {
    pub parts: Vec<Piece>,
}

/// One part of something, and what the plan does with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Piece {
    pub name: String,
    pub is: PieceState,
    /// What it does here, in a few words.
    pub does: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

/// What a plan does with a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PieceState {
    New,
    Changes,
    AsToday,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stages {
    /// Who uses the places: `Your site`.
    pub user: String,
    /// Where things are, from left to right.
    pub places: Vec<String>,
    pub stages: Vec<Stage>,
}

/// One moment of a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub name: String,
    pub says: String,
    /// What goes between the user and the places in this moment.
    pub flows: Vec<Flow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
    /// How far there is a way back from here. Absent for the moment before any change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way_back: Option<StageBack>,
}

/// Something that goes from one place to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    /// The user, or one of the places.
    pub from: String,
    pub to: String,
    /// What it does: `writes`, `reads`, `copies`. The drawing has a key for each.
    pub does: String,
}

/// The way back from one moment of a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StageBack {
    /// `Back in a minute`.
    Open(String),
    /// `No way back from step 7`.
    Closed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lanes {
    /// Where the line ends, in the unit its author counts in.
    pub end: u64,
    pub ticks: Vec<LaneTick>,
    pub lanes: Vec<Lane>,
}

/// A mark under the lanes: `5 min`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LaneTick {
    pub at: u64,
    pub label: String,
}

/// What happens along the line in one of the cases that are compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lane {
    pub name: String,
    /// What it adds up to: `10 tries`.
    pub says: String,
    /// Every moment something happens.
    pub at: Vec<u64>,
    /// The empty stretch worth naming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<LaneGap>,
    /// It shows them when the plan is done, not as they are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

/// A stretch where nothing happens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LaneGap {
    pub from: u64,
    pub to: u64,
    /// How long it is: `8 min 32 s`.
    pub says: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// The places the days go to. One that none of them names is refused.
    pub places: Vec<Place>,
    pub days: Vec<RouteDay>,
}

/// A place on the map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub name: String,
    pub lat: Degrees,
    pub lon: Degrees,
}

/// One day of a route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteDay {
    /// `Wed 14`.
    pub name: String,
    /// The places it goes through, by name.
    pub path: Vec<String>,
    pub rows: Vec<RouteRow>,
}

/// One thing of a day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteRow {
    /// `11:40`.
    pub at: String,
    pub what: String,
    /// Where it happens, when the map marks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Amounts {
    /// The sign that goes before each one: `$`. Empty for what is not money.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign: String,
    pub rows: Vec<AmountRow>,
    /// What the sum is: `A month`.
    pub total: String,
}

/// An amount, today and after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AmountRow {
    pub what: String,
    pub today: Amount,
    pub after: Amount,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TaskId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Tree {
    pub goal: String,
    /// Where it stands today: `12 a month now`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
    pub results: Vec<TreeResult>,
}

/// Something that has to be true for the goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TreeResult {
    pub what: String,
    pub measure: String,
    /// The steps that bring it about.
    pub steps: Vec<TaskId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Fork {
    pub question: String,
    /// The step that answers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<TaskId>,
    pub branches: Vec<Branch>,
}

/// An answer and what is done with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    pub answer: String,
    pub then: String,
    /// Not an answer anybody looks for: a tie, or none at all.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub odd: bool,
}

/// A drawing made by hand, for what none of the others tells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Image {
    /// The drawing, as SVG.
    pub svg: String,
    /// What it shows, for whoever cannot see it and for the terminal.
    pub says: String,
}
