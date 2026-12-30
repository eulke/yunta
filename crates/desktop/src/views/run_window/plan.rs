//! The card of a plan, and what stands beside it, as rows of a column.
//!
//! The daemon words the card, orders its blocks and measures its drawings. Here each line of a
//! block a person can point at is a row of its own, for the thread to paint the ones on show and
//! to measure again only the one that changes: a card is several windows tall, and a step that
//! ends moves nothing of what a person reads under it.
//!
//! A [`PlanRow`] holds what the card says there, word for word, and every [`Press`] a person has in
//! it, with its name and what it does. The painter looks its controls up by name, so Tab, which
//! goes by the row and not by what is painted, never misses one.

use gpui::SharedString;
use yunta_domain::breakdown::Breakdown;
use yunta_domain::document::Part;
use yunta_domain::id::{Digest, Timestamp};
use yunta_domain::plan::card::{
    AmountBar, AmountChange, BranchView, ChoiceView, DiffersRow, FirstRow, FollowView, LaneBar,
    LaneKey, LaneView, LimitRow, MoneyView, OutcomeRow, PieceView, PlanEvidence, PlanFact,
    PlanLink, PlanTarget, RiskRow, RouteMap, ScreenCaseView, ScreenView, Share, SinceRow,
    StageView, StepLine, StepRef, Tick, TitledParts, TouchRow, TreeResultView, UndoLook, UndoSays,
};
use yunta_domain::plan::PlanPlace;
use yunta_render::run_window::{Action, NoteOn, Quoted, RunWindow};

use super::paint::FILLED;
use super::piece::Does;
use super::text::Words;
use crate::run_window::{CardPart, Evidence, PlanPage};

/// The card a row is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OnPlan {
    pub(super) entry: SharedString,
    pub(super) document: Digest,
}

impl OnPlan {
    /// What stands beside the card for what it names.
    pub(super) fn evidence(&self, of: &PlanEvidence) -> Evidence {
        let page = |page| Evidence::Plan {
            document: self.document.clone(),
            page,
        };
        match of {
            PlanEvidence::Step { step } => Evidence::Step {
                document: self.document.clone(),
                step: step.clone(),
            },
            PlanEvidence::Proofs => page(PlanPage::Proofs),
            PlanEvidence::Touches => page(PlanPage::Touches),
            PlanEvidence::Cost => page(PlanPage::Cost),
            PlanEvidence::Sources => page(PlanPage::Sources),
            PlanEvidence::Change { path } => Evidence::File { path: path.clone() },
        }
    }

    pub(super) fn quoted(&self, place: &PlanPlace, words: &str) -> Quoted {
        Quoted {
            part: place.part.clone(),
            passage: place.passage,
            document: Some(self.document.clone()),
            removed: false,
            words: words.to_string(),
        }
    }

    fn leads(&self, to: &PlanTarget) -> Does {
        match to {
            PlanTarget::Block { block, place } => Does::GoToPart(CardPart {
                entry: self.entry.to_string(),
                block: block.clone(),
                place: place.clone(),
            }),
            PlanTarget::Evidence { evidence } => Does::Show(self.evidence(evidence), None),
            PlanTarget::Note { place, text } => Does::Act(Action::Note {
                place: self.quoted(place, ""),
                text: text.clone(),
            }),
        }
    }
}

/// Something a person presses in a row, by a name no other of the row has.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Press {
    pub(super) name: SharedString,
    /// What is heard, which says what it is about: several rows of a card show the same words.
    pub(super) label: SharedString,
    /// The words a link shows.
    pub(super) shows: SharedString,
    pub(super) does: Does,
    /// It is a note, and whether the box holds it.
    pub(super) note: Option<NoteOn>,
}

/// The name of the title of a card, in the row of its header.
pub(super) const TITLE: &str = "title";

/// The id of the control `name` in the row `key`. No row has a key like it.
pub(super) fn control(key: &str, name: &str) -> SharedString {
    format!("{key}#{name}").into()
}

/// The name of the control that opens `step`, in the part of the row that `scope` names.
pub(super) fn step_name(scope: &str, step: &StepRef) -> String {
    format!("{scope}step:{}", step.id)
}

/// Collects what a person presses in a row, in the order it is read.
pub(super) struct Presses<'a> {
    window: &'a RunWindow,
    on: &'a OnPlan,
    all: Vec<Press>,
}

impl<'a> Presses<'a> {
    pub(super) const fn of(window: &'a RunWindow, on: &'a OnPlan) -> Self {
        Self {
            window,
            on,
            all: Vec::new(),
        }
    }

    /// `label` is heard, so the marks around its code go.
    pub(super) fn does(mut self, name: &str, label: &str, does: Does) -> Self {
        let label = Words::coded(label).plain;
        self.all.push(Press {
            name: name.to_string().into(),
            shows: label.clone(),
            label,
            does,
            note: None,
        });
        self
    }

    pub(super) fn steps<'s>(
        mut self,
        scope: &str,
        steps: impl IntoIterator<Item = &'s StepRef>,
    ) -> Self {
        for step in steps {
            let of = PlanEvidence::Step {
                step: step.id.clone(),
            };
            let label = format!("Step {}", step.number);
            self = self.evidence(&step_name(scope, step), &label, &of);
        }
        self
    }

    pub(super) fn evidence(self, name: &str, label: &str, of: &PlanEvidence) -> Self {
        let shows = Does::Show(self.on.evidence(of), None);
        self.does(name, label, shows)
    }

    pub(super) fn leads(self, name: &str, label: &str, to: &PlanTarget) -> Self {
        let leads = self.on.leads(to);
        self.does(name, label, leads)
    }

    /// A link of a row that is about `about`. Nothing where nobody can take the note it leaves.
    pub(super) fn link(self, name: &str, link: &PlanLink, about: &str) -> Self {
        let PlanTarget::Note { place, text } = &link.to else {
            return self.leads(name, &link.label, &link.to);
        };
        let stands = (self.window).note_on(&self.on.quoted(place, ""), text);
        let Some(stands) = stands else {
            return self;
        };
        let shows = stands.says(&link.label);
        let presses = self.leads(name, &format!("{shows}: {about}"), &link.to);
        let mut presses = presses.showing(shows);
        if let Some(press) = presses.all.last_mut() {
            press.note = Some(stands);
        }
        presses
    }

    /// The last one shows `words`, fewer than what is heard.
    pub(super) fn showing(mut self, words: &str) -> Self {
        if let Some(press) = self.all.last_mut() {
            press.shows = Words::coded(words).plain;
        }
        self
    }

    pub(super) fn all(self) -> Vec<Press> {
        self.all
    }
}

/// A part of the card a person can write on.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AtPlace {
    /// With the words a note quotes when the person selected none.
    pub(super) place: Quoted,
    /// What taking it to the box says. `None` where nobody writes.
    pub(super) quotes: Option<SharedString>,
}

impl AtPlace {
    /// The names of what a person does with it: Tab stops at the first one, and an arrow goes to
    /// the other.
    pub(super) const QUOTE: &'static str = "quote";
    pub(super) const ASK: &'static str = "ask";

    pub(super) const fn stop(&self) -> &'static str {
        if self.quotes.is_some() {
            Self::QUOTE
        } else {
            Self::ASK
        }
    }

    pub(super) fn is(&self, place: &PlanPlace) -> bool {
        self.place.part == place.part && self.place.passage == place.passage
    }
}

/// The ground of a part of the card, which tells it from the rest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Ground {
    #[default]
    Card,
    /// What moved since a person last read the plan.
    Moved,
    /// What they look at before they answer.
    First,
}

/// The air and the lines around a row, from the edge of the card in.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Air {
    /// Over the ground of the part.
    pub(super) before: f32,
    /// A line from side to side of the card, where a part starts.
    pub(super) rule: bool,
    pub(super) ground: Ground,
    pub(super) top: f32,
    /// A line over what the row says, no wider than it.
    pub(super) line: bool,
    /// Under that line.
    pub(super) under: f32,
    pub(super) bottom: f32,
    /// A line from side to side under the row, where a part ends.
    pub(super) closes: bool,
}

/// The place of a sign on the line that goes down through the steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Along {
    pub(super) first: bool,
    pub(super) last: bool,
}

/// The line of time the steps share.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Lanes {
    pub(super) ticks: Vec<Tick>,
    pub(super) now: Option<Share>,
}

/// What a person decides or does between two steps.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Person {
    pub(super) who: String,
    pub(super) what: String,
    pub(super) when: Option<String>,
    pub(super) until: Option<Timestamp>,
    pub(super) past: bool,
}

/// One line of the steps, over the line of time when they have one.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct InSteps {
    pub(super) is: StepsLine,
    pub(super) bars: Vec<LaneBar>,
    pub(super) lanes: Option<Lanes>,
    pub(super) along: Along,
    /// Its line of time is of dates, which a narrow column shows too.
    pub(super) calendar: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum StepsLine {
    Step(Box<StepLine>),
    Person(Box<Person>),
    After(String),
}

/// The parts of the card, by the names over them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Head {
    pub(super) title: SharedString,
    /// How much of it is built, painted in the place of what the card says of that.
    pub(super) built: Option<Breakdown>,
    pub(super) says: Option<SharedString>,
    /// The block each name goes to.
    pub(super) index: Vec<(SharedString, SharedString)>,
    /// Whether it is open, for one that a person opens and closes: another round took its place.
    pub(super) folds: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeadingLook {
    Part,
    /// Of the opening of the card, which reads as one piece.
    Opening,
    /// Of what to look at first.
    First,
}

/// How a word of what the plan touches looks beside the ones that are there already.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Touched {
    pub(super) row: TouchRow,
    /// It is a name of the world outside, and no path.
    pub(super) outside: bool,
}

/// What a row says, by how it is painted.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum PlanSays {
    Head(Box<Head>),
    Heading {
        text: SharedString,
        look: HeadingLook,
    },
    Since(Box<SinceRow>),
    Differs(Box<DiffersRow>),
    Claim {
        text: String,
        before: Option<String>,
    },
    Why {
        text: String,
        from: Vec<String>,
    },
    /// What the marks of the lanes mean, and the line of time over them.
    LanesHead {
        key: Vec<LaneKey>,
        lanes: Option<Lanes>,
        calendar: bool,
    },
    InSteps(Box<InSteps>),
    Phase(String),
    /// Where the way back changes.
    Line {
        says: String,
        undo: UndoLook,
    },
    Facts(Vec<PlanFact>),
    First(Box<FirstRow>),
    /// The names of the columns of what follows.
    Columns(Vec<String>, Columns),
    Outcome(Box<OutcomeRow>, Vec<String>),
    Risk(Box<RiskRow>, Vec<String>),
    How {
        text: Option<String>,
        changed: bool,
        parts: Option<TitledParts>,
        follow: Option<FollowView>,
    },
    Money(Box<MoneyView>),
    Choice(Box<ChoiceView>),
    Limit {
        /// The name of its kind, over the first one.
        name: Option<String>,
        row: Box<LimitRow>,
    },
    Drawing {
        drawn: Box<Drawn>,
        /// What it draws, for somebody who does not see it.
        heading: SharedString,
    },
    /// A quiet line under what it is about.
    Quiet(String),
    Source {
        says: String,
        missed: Option<String>,
        label: String,
    },

    // Beside the card.
    /// What a step does, with what is known of it in a few words each.
    Tags {
        says: Vec<String>,
        undo: UndoSays,
    },
    /// What it sends or signs, a paragraph a line.
    Wording(String),
    Path(String),
    /// The proof of a step, before a person opens it.
    Proof {
        heading: &'static str,
        first: String,
        open: bool,
    },
    ProofOf {
        step: StepRef,
        title: String,
    },
    Touched(Box<Touched>),
    Amount(Box<AmountBar>),
}

/// A drawing that stands in one row. Not the dates of the steps, which are a row each.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Drawn {
    Words {
        was: String,
        now: String,
    },
    Screens(Screens),
    Parts(Vec<PieceView>),
    Stages {
        user: String,
        flows: Vec<String>,
        stages: Vec<StageView>,
        /// What the numbers alone in it are.
        numbers: Option<String>,
    },
    Lanes {
        ticks: Vec<Tick>,
        lanes: Vec<LaneView>,
    },
    Route(RouteMap),
    Amounts {
        heads: Vec<String>,
        rows: Vec<AmountChange>,
        total: AmountChange,
    },
    Tree {
        goal: String,
        today: Option<String>,
        results: Vec<TreeResultView>,
    },
    Fork {
        question: String,
        step: Option<StepRef>,
        branches: Vec<BranchView>,
    },
    Image {
        svg: String,
        says: String,
    },
}

/// A screen of the product, as it is today and as it is after in each case.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Screens {
    pub(super) heads: Vec<String>,
    pub(super) today: Option<ScreenView>,
    pub(super) after: Vec<ScreenCaseView>,
    /// What goes before the names of the cases.
    pub(super) choose: Option<String>,
    /// What the numbers alone in it are.
    pub(super) numbers: Option<String>,
    /// The case a person chose to see.
    pub(super) shows: usize,
}

/// How the columns of a table share its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Columns {
    Outcomes,
    Risks,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct PlanRow {
    pub(super) on: OnPlan,
    /// The block of the card it is of. `None` for its header, and for what stands beside it.
    pub(super) block: Option<SharedString>,
    /// The place of a decision that block is, for the kinds a person has read once it was in front
    /// of them.
    pub(super) reads: Option<&'static str>,
    pub(super) says: PlanSays,
    pub(super) air: Air,
    pub(super) place: Option<AtPlace>,
    pub(super) presses: Vec<Press>,
}

impl PlanRow {
    /// A row of what stands beside the card.
    pub(super) fn beside(on: &OnPlan, says: PlanSays) -> Self {
        Self {
            on: on.clone(),
            block: None,
            reads: None,
            says,
            air: Air::default(),
            place: None,
            presses: Vec::new(),
        }
    }

    pub(super) fn at(mut self, place: AtPlace) -> Self {
        self.place = Some(place);
        self
    }

    pub(super) const fn top(mut self, air: f32) -> Self {
        self.air.top = air;
        self
    }

    pub(super) const fn bottom(mut self, air: f32) -> Self {
        self.air.bottom = air;
        self
    }

    /// The ids of its controls, in the order Tab goes through them.
    pub(super) fn controls(&self, key: &str) -> Vec<SharedString> {
        let is_counted = matches!(&self.says, PlanSays::Head(head) if head.built.is_some());
        let count = is_counted.then(|| format!("{}/{FILLED}", control(key, TITLE)).into());
        let presses = self.presses.iter().map(|press| &*press.name);
        let acts = self.place.iter().map(|place| place.stop());
        let named = presses.chain(acts).map(|name| control(key, name));
        count.into_iter().chain(named).collect()
    }

    pub(super) fn press(&self, name: &str) -> Option<&Press> {
        self.presses.iter().find(|press| *press.name == *name)
    }

    /// Whether it is where `part` leads, or a row of its block when that names no place.
    pub(super) fn is_of(&self, part: &CardPart) -> bool {
        let of_block = *self.on.entry == part.entry && self.block.as_deref() == Some(&part.block);
        let at = |place| {
            let held = self.place.as_ref();
            held.is_some_and(|held| held.is(place)) || self.is_the_step(&place.part)
        };
        of_block && part.place.as_ref().is_none_or(at)
    }

    /// Whether it is the line of the step `part`, which a person writes on in what opens beside.
    fn is_the_step(&self, part: &Part) -> bool {
        let (PlanSays::InSteps(line), Part::Step { step }) = (&self.says, part) else {
            return false;
        };
        matches!(&line.is, StepsLine::Step(held) if held.step.id == *step)
    }
}

/// How wide the column of a card is, which its parts are laid by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Fold {
    /// Things that were side by side stand one under another.
    Narrow,
    /// Drawings with many parts take less across.
    Middle,
    Wide,
}

impl Fold {
    /// Under this width a table of three columns breaks every word.
    const NARROW: f32 = 520.;

    /// Under this one a row of parts does.
    const MIDDLE: f32 = 600.;

    pub(super) fn of(width: f32) -> Self {
        if width < Self::NARROW {
            Self::Narrow
        } else if width < Self::MIDDLE {
            Self::Middle
        } else {
            Self::Wide
        }
    }

    pub(super) const fn is_narrow(self) -> bool {
        matches!(self, Self::Narrow)
    }

    pub(super) const fn is_wide(self) -> bool {
        matches!(self, Self::Wide)
    }
}
