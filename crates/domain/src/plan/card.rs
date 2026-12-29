//! A plan as a person reads it: worded, numbered and measured once, so a screen only paints it.
//!
//! [`PlanCard`] is a list of blocks in the order they are read. The daemon decides the order, the
//! words, which part comes first at each moment of the run, and where every mark of a drawing
//! falls. A screen loops over the blocks and paints each kind it knows. It holds no sentence, no
//! sum and no rule about when something shows, so the same plan says the same in the browser, the
//! desktop and the terminal. [`Telling`](super::telling::Telling) makes one.
//!
//! Every block is short of code: what a step changes, line by line, and how its proof reads are in
//! the plan itself, which a reader opens beside the card with its [`PlanPanes`].
//!
//! Texts hold code between backticks (`` `src/retry.rs` ``), and nothing else of Markdown.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::picture::ScreenItemKind;
use super::{PlanPlace, PlannedFile, Touch, Wording};
use crate::event::DecisionKind;
use crate::id::{TaskId, Timestamp};

/// A plan, ready to paint. Not [`PlanDocument`](super::PlanDocument), which is what its author
/// wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanCard {
    /// `Plan`, `Plan in progress`, `Plan done`.
    pub title: String,
    pub standing: PlanStanding,
    /// `round 2`, `1 of 3 steps done, 1 failed`, `2 things differ`. Absent when the title says it
    /// all. While the plan is built, a screen with signs counts [`Self::steps`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub says: Option<String>,
    pub blocks: Vec<PlanBlock>,
}

/// How a plan stands. Not how one of its steps goes, which is a [`PlanStepState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStanding {
    /// Nobody builds it: it waits for a yes, or this run leaves it to somebody else.
    Proposed,
    Building,
    /// The run ended before its steps did.
    Stopped,
    Built,
    /// A later round took its place. A person has nothing left to do with it, so a screen shows it
    /// folded.
    Replaced,
}

impl PlanStanding {
    /// Whether its steps count, some done and some not.
    #[must_use]
    pub const fn is_counted(self) -> bool {
        matches!(self, Self::Building | Self::Stopped)
    }
}

impl PlanCard {
    /// Every line about a step, in the order the card has them.
    pub fn steps(&self) -> impl Iterator<Item = &StepLine> {
        let views = self.blocks.iter().filter_map(|block| match &block.body {
            PlanBlockBody::Steps(view)
            | PlanBlockBody::Picture {
                painted: Painted::Calendar(view),
                ..
            } => Some(view),
            _ => None,
        });
        let rows = views.flat_map(|view| &view.rows);
        rows.filter_map(|row| match row {
            StepRow::Step(line) => Some(line),
            _ => None,
        })
    }
}

/// One part of the card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanBlock {
    /// Names it inside its card: `outcomes`. A link goes there, and it keeps its value while the
    /// run moves.
    pub id: String,
    /// Its name in the index over the card: `What changes`. Absent for what the index leaves out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    pub body: PlanBlockBody,
}

/// What a block holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanBlockBody {
    /// What the person's note changed, in the round after it.
    Since {
        rows: Vec<SinceRow>,
    },
    /// What came out other than the approved plan said. A test that was there before goes first.
    Differs {
        rows: Vec<DiffersRow>,
    },
    /// What is true when it is done.
    Claim {
        text: String,
        /// `Round 1 said: No webhook retry waits more than 30 seconds`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        place: PlanPlace,
    },
    Why {
        text: String,
        /// Where the reason comes from. Code stands between backticks.
        from: Vec<String>,
        place: PlanPlace,
    },
    Steps(StepsView),
    Picture {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// What the numbers alone in the drawing are: `a step of the plan`. Absent when it has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        numbers: Option<String>,
        place: PlanPlace,
        painted: Painted,
    },
    /// Time, cost, what it touches and how far it goes back, always in that order.
    Facts {
        facts: Vec<PlanFact>,
    },
    /// `Look at these first`.
    First {
        rows: Vec<FirstRow>,
    },
    Outcomes {
        /// `What changes`, `Today`, `After`.
        heads: Vec<String>,
        rows: Vec<OutcomeRow>,
        /// Said when nothing gets worse.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    How {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parts: Option<TitledParts>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow: Option<FollowView>,
        /// This round changed something of it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        changed: bool,
        place: PlanPlace,
    },
    Money(MoneyView),
    Choices {
        rows: Vec<ChoiceView>,
    },
    Risks {
        /// `What happens`, `How it shows`, `What is done then`.
        heads: Vec<String>,
        rows: Vec<RiskRow>,
    },
    Limits {
        groups: Vec<LimitGroup>,
    },
    /// What was considered and has nothing to say: `No choices were made for you.`
    Nothing {
        text: String,
    },
    /// The last line: what its author read, and what they could not.
    Source {
        /// `Read 6 sources`.
        says: String,
        /// `Could not read the webhooks dashboard`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        missed: Option<String>,
        /// `Where this comes from`.
        link: PlanLink,
    },
}

/// A text that may have been another one the round before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Worded {
    pub text: String,
    /// What it said the round before, shown struck through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
    /// This round changed it or something under it, and there is no earlier text to show.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

/// A step of the plan, as a person refers to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepRef {
    pub id: TaskId,
    pub number: u32,
}

/// Words a person can press.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanLink {
    /// `See the other two ways`.
    pub label: String,
    pub to: PlanTarget,
}

/// Where a press leads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanTarget {
    /// Another block of the same card, or the row of it at `place`.
    Block {
        block: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<PlanPlace>,
    },
    /// The evidence beside the card.
    Evidence { evidence: PlanEvidence },
    /// A note on `place` goes to the box with this text, and comes out with a second press.
    Note { place: PlanPlace, text: String },
}

/// What the evidence beside a plan can show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanEvidence {
    Step {
        step: TaskId,
    },
    /// How each step is proven.
    Proofs,
    Touches,
    Cost,
    Sources,
    /// A file the run changed.
    Change {
        path: String,
    },
}

/// One thing the note of the round before moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SinceRow {
    /// `Choice`, `Step 1`, `Time and cost`.
    pub what: String,
    pub says: String,
    /// Absent for what is no longer there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<PlanTarget>,
}

/// One thing that came out other than approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiffersRow {
    /// `Step 1 changed an existing test`.
    pub what: String,
    /// What it expected and expects now, and what the review said of it.
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<StepRef>,
    pub link: PlanLink,
}

/// One of the four facts of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanFact {
    /// `Time`, `Opens`, `Cost`, `Touches`, `Undo`.
    pub name: String,
    pub value: String,
    /// Where the value comes from, or what it means. Absent when it says it all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small: Option<String>,
    /// This round changed it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
    /// How far it goes back. Only `Undo` has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<UndoLook>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<PlanEvidence>,
}

/// How far something goes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UndoLook {
    /// All of it, at no cost.
    Free,
    /// Up to a point, or at a cost.
    Until,
    /// Not at all.
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FirstRow {
    /// A sentence of its own, with its stop.
    pub what: String,
    pub why: String,
    pub links: Vec<PlanLink>,
    pub place: PlanPlace,
    /// This round added it or changed it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutcomeRow {
    pub what: String,
    /// `nothing like it` when there is none.
    pub today: String,
    pub after: Worded,
    /// It comes true and is worse than today.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worse: bool,
    /// How it is checked: `Step 1 checks it`, `Its proof passes`.
    pub checked: String,
    pub stands: OutcomeStands,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<PlanEvidence>,
    pub place: PlanPlace,
}

/// Whether an outcome came true.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeStands {
    /// Nobody checked it yet, or nothing the engine runs can.
    Open,
    Holds,
    Fails,
    /// Nobody built what brings it, so it is as it was. What it would be after is struck through,
    /// and nothing else of the row: the rest is still true.
    Dropped,
}

impl OutcomeStands {
    /// Whether something said if it came true. A sign goes only before that: of the rest the words
    /// of the row say all there is.
    #[must_use]
    pub const fn is_judged(self) -> bool {
        matches!(self, Self::Holds | Self::Fails)
    }
}

/// The steps in their order, with when each one happens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepsView {
    /// What each mark of the lanes means. Empty when there are no lanes.
    pub key: Vec<LaneKey>,
    /// The marks over the lanes. Empty when there are no lanes: with one step, or when the run does
    /// not know when each one happened.
    pub ticks: Vec<Tick>,
    /// Where the work is, while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<Share>,
    pub rows: Vec<StepRow>,
}

/// How far along something is, in ten-thousandths of the whole: 0 to 10 000.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[schemars(transparent)]
pub struct Share(pub u16);

impl Share {
    pub const WHOLE: Self = Self(10_000);

    /// `part` of `whole`, never past it. Nothing of nothing is nothing.
    #[must_use]
    pub fn of(part: u64, whole: u64) -> Self {
        let part = u128::from(part.min(whole)) * u128::from(Self::WHOLE.0);
        let share = part.checked_div(u128::from(whole)).unwrap_or_default();
        Self(u16::try_from(share).unwrap_or(Self::WHOLE.0))
    }

    /// The place that is as far along the stretch between two others.
    #[must_use]
    pub(super) fn within(self, from: Self, to: Self) -> Self {
        let long = u32::from(to.0.saturating_sub(from.0));
        let part = u32::from(self.0) * long / u32::from(Self::WHOLE.0);
        let part = u16::try_from(part).unwrap_or(Self::WHOLE.0);
        Self(from.0.saturating_add(part))
    }

    /// The same as a fraction of one, for whoever paints it.
    #[must_use]
    pub fn fraction(self) -> f32 {
        f32::from(self.0) / f32::from(Self::WHOLE.0)
    }
}

/// A label at a place of a line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tick {
    pub at: Share,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaneKey {
    pub mark: LaneMark,
    /// `decides when it ends`, `has time to spare`.
    pub says: String,
}

/// How a stretch of a lane looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LaneMark {
    /// A step that sets when the plan ends.
    Sets,
    /// A step that has time to spare.
    Loose,
    Done,
    Working,
    Failed,
    /// It has begun and stands still for an answer.
    Held,
    /// It began, and the run ended before it did.
    Stopped,
    /// Not begun.
    Left,
    /// What the workflow does with the plan built: its review.
    After,
    /// Time that passes before a question.
    Wait,
    /// Time to spare before the end moves.
    Spare,
    /// Where a person is needed.
    You,
}

/// A stretch of a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaneBar {
    pub from: Share,
    pub to: Share,
    pub mark: LaneMark,
}

/// One line of the steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepRow {
    /// The stretch the steps under it belong to.
    Phase {
        name: String,
    },
    Step(StepLine),
    /// What a person decides, or does, between two steps.
    Person {
        /// `You`, or `An approver` when the workflow names who answers.
        who: String,
        /// It goes on from there: `sign the lease`.
        what: String,
        /// `Monday 11 January`, `after 4 days with no difference`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when: Option<String>,
        /// The moment the run asks, while it waits for that moment. A screen says how long is left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<Timestamp>,
        /// It was answered.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        past: bool,
        bars: Vec<LaneBar>,
    },
    /// What the workflow does with the plan built: `Then review`.
    After {
        says: String,
        bars: Vec<LaneBar>,
    },
    /// `No way back from here`.
    Line {
        says: String,
        undo: UndoLook,
    },
}

/// A step of the plan, with how it goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepLine {
    pub step: StepRef,
    pub place: PlanPlace,
    pub title: Worded,
    pub state: PlanStepState,
    /// The files it changes. Empty for a step that is not about files.
    pub files: Vec<String>,
    /// What stands under the title, one thing each: who does it when no agent does, before the rest,
    /// then `after 1`, `4 min to spare`, `working now`.
    pub says: Vec<String>,
    /// When it happens or how long it takes, for a screen with no room for the lanes. Absent when
    /// it is over and the run does not know when it happened.
    pub when: Option<String>,
    /// What it did beside the plan: `` Also changes `docs/limits.md`, not in the plan``.
    pub also: Vec<String>,
    pub bars: Vec<LaneBar>,
}

/// How a step of a plan goes, on its card and wherever else a run shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanStepState {
    /// Nobody builds the plan yet.
    Proposed,
    /// The run builds the plan, and nobody works on it.
    Pending,
    Running,
    /// A person must answer something about it, or say how to go on after its failure.
    Waiting {
        on: DecisionKind,
    },
    /// The run stopped halfway through it.
    Stopped,
    Done,
    /// It failed and nobody is asked.
    Failed,
    /// Nobody builds it any more: a person left it out, or one it waits for.
    LeftOut,
}

impl PlanStepState {
    /// Whether an agent works on it or stands still for an answer. Not one that failed, which may
    /// wait for an answer too.
    #[must_use]
    pub fn is_under_way(self) -> bool {
        match self {
            Self::Running => true,
            Self::Waiting { on } => on != DecisionKind::Failure,
            Self::Proposed
            | Self::Pending
            | Self::Stopped
            | Self::Done
            | Self::Failed
            | Self::LeftOut => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MoneyView {
    /// `Where the $48,300 goes`.
    pub title: String,
    /// How much of the most it may cost is spoken for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<CapView>,
    pub rows: Vec<AmountBar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub place: PlanPlace,
}

/// What is left of a limit: `$6,700 to spare · $55,000 at most`, `For all 9: $292 to spare ·
/// $4,000 at most`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapView {
    pub used: Share,
    pub says: String,
}

/// An amount with its bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AmountBar {
    pub what: String,
    pub steps: Vec<StepRef>,
    pub bar: Share,
    pub amount: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChoiceView {
    pub question: String,
    pub steps: Vec<StepRef>,
    /// The person picked another option in this round.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
    /// What the options are compared on. Empty when each says it in its own words.
    pub compared_on: Vec<String>,
    /// The one the plan takes goes first.
    pub options: Vec<OptionView>,
    pub place: PlanPlace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionView {
    pub name: String,
    pub says: String,
    pub values: Vec<String>,
    /// The plan takes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub picked: bool,
    /// `Prefer this`. Absent for the one the plan takes, and once nobody can change the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PlanLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RiskRow {
    pub what: String,
    pub shows: String,
    pub then: String,
    pub steps: Vec<StepRef>,
    pub place: PlanPlace,
    /// This round added it or changed it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

/// One kind of limit: `Stays the same`, `Left out`, `Not checked`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LimitGroup {
    pub name: String,
    pub rows: Vec<LimitRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LimitRow {
    /// A sentence of its own, with its stop. Absent for what stays the same, which is one
    /// sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what: Option<String>,
    pub says: String,
    /// Leaving it out leaves something without protection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unprotected: bool,
    /// The step that finds out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<StepRef>,
    /// `Add it`, `Check it first`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PlanLink>,
    pub place: PlanPlace,
    /// This round added it or changed it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

/// A real case followed from end to end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FollowView {
    pub title: String,
    pub rows: Vec<FollowLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FollowLine {
    pub at: String,
    pub what: String,
    pub steps: Vec<StepRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TitledParts {
    pub title: String,
    pub parts: Vec<PieceView>,
}

/// A part of something and what the plan does with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PieceView {
    pub name: String,
    pub is: PieceLook,
    /// `new`, `changes`, `as today`.
    pub says: String,
    pub does: String,
    pub steps: Vec<StepRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PieceLook {
    New,
    Changes,
    AsToday,
}

/// A drawing with every place in it worked out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Painted {
    Words {
        was: String,
        now: String,
    },
    Screens {
        /// `Today`, `After`.
        heads: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        today: Option<ScreenView>,
        after: Vec<ScreenCaseView>,
        /// What goes before the names of the cases, which choose the screen: `See it when`. Absent
        /// with a single one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        choose: Option<String>,
    },
    Parts {
        parts: Vec<PieceView>,
    },
    Stages {
        user: String,
        /// What flows, in the order of the key. A flow names one by its place here.
        flows: Vec<String>,
        stages: Vec<StageView>,
    },
    Lanes {
        ticks: Vec<Tick>,
        lanes: Vec<LaneView>,
    },
    /// The steps over their dates. No other block then holds the steps.
    Calendar(StepsView),
    Route(RouteMap),
    Amounts {
        /// `Today`, `After`.
        heads: Vec<String>,
        rows: Vec<AmountChange>,
        /// `A month`, with its two sums.
        total: AmountChange,
    },
    Tree {
        goal: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        today: Option<String>,
        results: Vec<TreeResultView>,
    },
    Fork {
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<StepRef>,
        branches: Vec<BranchView>,
    },
    Image {
        svg: String,
        says: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenView {
    pub name: String,
    pub items: Vec<ScreenItemView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenItemView {
    pub is: ScreenItemKind,
    pub says: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<StepRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenCaseView {
    pub when: String,
    pub screen: ScreenView,
}

/// One moment of a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StageView {
    pub name: String,
    pub says: String,
    pub steps: Vec<StepRef>,
    pub places: Vec<StagePlace>,
    pub flows: Vec<StageFlow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way_back: Option<StageWay>,
}

/// A place in one moment of a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StagePlace {
    pub name: String,
    pub is: StagePlaceIs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StagePlaceIs {
    /// Nothing went there yet, so it is not drawn.
    Absent,
    /// Something goes to it or comes from it.
    Used,
    /// It is there and nothing uses it.
    Idle,
}

/// An arrow of a moment: between the user and a place, or between two places.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StageFlow {
    pub from: StageEnd,
    pub to: StageEnd,
    /// The place of its name in the key.
    pub flow: u32,
}

/// Where an arrow starts or ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StageEnd {
    User,
    Place { at: u32 },
}

/// The way back, said once under the moments in a row that share it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StageWay {
    pub says: String,
    pub undo: UndoLook,
    /// How many moments it covers, this one included. Zero for one that an earlier one covers.
    pub covers: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaneView {
    pub name: String,
    pub says: String,
    pub after: bool,
    pub steps: Vec<StepRef>,
    /// Where the last thing happens: the strip ends there.
    pub end: Share,
    /// Where each thing happens, from the start of the line.
    pub at: Vec<Share>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<LaneGapView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaneGapView {
    pub from: Share,
    pub to: Share,
    pub says: String,
}

/// A map with its days, laid out so that nothing on it covers another thing. Its measures are
/// points: a pixel each when it is `wide` pixels wide. A screen makes all of it larger or smaller
/// at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RouteMap {
    pub wide: u16,
    pub high: u16,
    pub places: Vec<PlaceView>,
    pub ways: Vec<WayView>,
    pub days: Vec<RouteDayView>,
    /// None where every corner of the map is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<MapScale>,
}

/// A point of a map, from its top left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Spot {
    pub x: u16,
    pub y: u16,
}

/// A place of a map. One with neither a number nor a name is only where a way turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlaceView {
    pub name: String,
    pub at: Spot,
    /// None when nothing of the days happens there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<RoutePin>,
    /// None where its name would cover something of the map, and then the rows of the days say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<PlaceLabel>,
}

/// What marks a place on the map and in every row that names it. Its circle is 20 points wide on
/// the map, with its rim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoutePin {
    pub number: u32,
    /// The one of the first day that goes there.
    pub shade: DayShade,
}

/// How dark what belongs to a day is: from the first day, the lightest, to the last one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DayShade {
    Light,
    Whole,
    Dark,
}

impl DayShade {
    /// The one of the day `nth` of so many, counted from zero.
    #[must_use]
    pub fn of(nth: usize, days: usize) -> Self {
        if days < 2 {
            return Self::Whole;
        }
        // Half way rounds up.
        match (nth * 4 + days - 1) / (2 * (days - 1)) {
            0 => Self::Light,
            1 => Self::Whole,
            _ => Self::Dark,
        }
    }
}

/// Where a name stands: `at` is the end of its line that `anchor` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlaceLabel {
    pub at: Spot,
    pub anchor: Anchor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    Start,
    Middle,
    End,
}

/// The way of a day from a place to the next one: a curve drawn towards the point it goes `by`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WayView {
    pub shade: DayShade,
    pub from: Spot,
    pub by: Spot,
    pub to: Spot,
}

/// A line that goes `wide` points from `at`, and how far that is: `10 km`, over its middle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MapScale {
    pub at: Spot,
    pub wide: u16,
    pub says: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RouteDayView {
    pub name: String,
    /// The places it goes through, by their place in the list.
    pub path: Vec<u32>,
    /// The names of all of them, when the map has no room for the name of one that no row says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goes: Option<String>,
    pub rows: Vec<RouteLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RouteLine {
    pub at: String,
    pub what: String,
    /// Where it happens, by its place in the list. None when the plan does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<u32>,
}

/// An amount as it is today and as the plan leaves it, each with its bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AmountChange {
    pub what: String,
    pub steps: Vec<StepRef>,
    pub today: String,
    pub after: String,
    pub today_bar: Share,
    pub after_bar: Share,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TreeResultView {
    pub what: String,
    pub measure: String,
    pub actions: Vec<TreeAction>,
}

/// A step under the result it brings about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TreeAction {
    pub step: StepRef,
    pub what: String,
    pub who: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BranchView {
    pub answer: String,
    pub then: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub odd: bool,
}

/// What the evidence beside a plan says of it, worded once like its card. The proofs of each step
/// are in the plan itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanPanes {
    pub steps: Vec<StepPane>,
    pub touches: TouchesPane,
    pub cost: CostPane,
    pub sources: SourcesPane,
}

/// A step, opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepPane {
    pub step: StepRef,
    /// `1. Cap the wait at 30 seconds`.
    pub title: String,
    pub does: String,
    /// `builder · Opus 5.6`, `9 min`, `after 1`, `waits for nothing`.
    pub says: Vec<String>,
    /// `Can be undone`, `No way back after this step`.
    pub undo: UndoSays,
    /// What it sends or signs, word for word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wording: Option<Wording>,
    pub changes: Vec<PlannedFile>,
    /// What it leaves in somebody's hands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaves: Option<String>,
    /// What could go wrong here, one text each.
    pub risks: Vec<String>,
    /// What was decided for this step, one text each.
    pub choices: Vec<String>,
    /// Why nobody built it: `You left it out: “Keep it until June.”`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<String>,
    /// What it did with files the plan does not name.
    pub also: Vec<UnplannedView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UndoSays {
    pub undo: UndoLook,
    pub says: String,
}

/// A file the approved plan does not name, for who opens the step that needed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnplannedView {
    /// `An existing test it also changed`, `Also changed, not in the plan`.
    pub heading: String,
    pub path: String,
    /// The run changed it, so there is a change to open.
    pub changed: bool,
    /// Why the step needed it, in its own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// What the review said of it. Only for a test that was there before the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
}

/// The files a run changed that no plan of it names, for whoever decides on the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotInThePlan {
    /// `Two files were not in the plan. One is an existing test.`
    pub says: String,
    /// The path of the one whose change those words open: a test before any other file.
    pub opens: String,
}

/// `What it touches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TouchesPane {
    pub rows: Vec<TouchRow>,
    /// What stands outside the repository, or that nothing does.
    pub outside: Vec<TouchRow>,
    pub nothing_outside: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TouchRow {
    /// `new`, `changes`, `reads`. Once the plan is built, what came of it: `added`, `not changed`.
    pub says: String,
    pub touch: Touch,
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub steps: Vec<StepRef>,
}

/// What the cost pays for, and where the time and the cost come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CostPane {
    pub title: String,
    pub rows: Vec<AmountBar>,
    /// `From the last 14 runs of this workflow.`, `Estimated by the planner.`
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourcesPane {
    pub read: Vec<String>,
    pub missed: Vec<String>,
    /// `builder · Opus 5.6 · High · in 1 min 12 s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_by: Option<String>,
}
