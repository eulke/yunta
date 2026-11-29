//! See [`super`]. The user's packs outside any repository: the packs' page on the user's
//! store alone, which belongs to no repository, opened from the signpost by `p` as
//! `yunta pack list --global` lists them there, under the trail `yunta › the user's packs`.
//! What its keys do they do to the user's packs, as on the packs' page over a repository's
//! workflows (`catalog::packs`, the one view both stand on), but for `g`, since no project's
//! store stands to turn to, and `n`, since a new pack is a project's work. Escape on the
//! listing goes back to the signpost; a page standing in the listing's place scrolls, and
//! starts at its first line when another stands.

use jiff::Timestamp;
use surco::components::{Laid, Legend, Measure, Region, Screen, Sight};
use surco::look::Look;
use yunta_api::Remark;
use yunta_core::step::{Arg, NextStep};
use yunta_render::page::WhatItTakes;
use yunta_render::screen::StageKeys;

use super::catalog::packs::{PacksStanding, PacksView};
use super::catalog::Next;
use super::over_the_field::{attending_over_the_field, in_the_fields_frame, KeyA};
use super::{Act, Want};
use crate::prompt::Stroke;
use crate::scroll::Scroll;
use crate::{FollowedRuns, Operation, Outcome, Ticket};

/// The user's packs, alone, outside any repository.
#[derive(Debug, Clone)]
pub struct UsersPacksStage {
    packs: Box<PacksView>,
    /// Where a page standing in the listing's place is scrolled to.
    scroll: Scroll,
}

impl UsersPacksStage {
    /// The user's packs, yet to be read.
    pub(crate) fn new() -> Self {
        let (packs, _) = PacksView::users_alone();
        UsersPacksStage {
            packs: Box::new(packs),
            scroll: Scroll::default(),
        }
    }

    /// What the stage asks for as it opens: the user's packs.
    pub(crate) fn opening(&self) -> Vec<Want> {
        vec![Want::Work(self.packs.read_again())]
    }

    /// The listing or the page in its place, under the trail that names the user's packs, in
    /// the frame of the field `followed` keeps at `now`, a line typed in what stands over it
    /// where `typed`; and the keys.
    pub(crate) fn screen(
        &self,
        look: &Look,
        followed: &FollowedRuns,
        now: Timestamp,
        typed: bool,
    ) -> Screen {
        let (doc, legend) = self.packs.screen(look, followed.can_ask_for_a_run());
        let region = match self.packs.typing() {
            true => Region::of_a_page(doc).measured(question()),
            false => Region::of_a_page(doc),
        };
        let mut screen = Screen::new(region.in_sight(self.sight()));
        screen.trail = [yunta_render::screen::YUNTA, self.packs.place()]
            .map(String::from)
            .into_iter()
            .chain(self.packs.trail())
            .collect();
        screen.legend = legend;
        screen.typed = self.packs.typing();
        let a = match self.takes_itself('a') {
            true => KeyA::TheStagesOwn,
            false => KeyA::Attends,
        };
        let typed = typed || screen.typed;
        in_the_fields_frame(&mut screen, followed, now, typed, a);
        screen
    }

    /// Whether what stands takes `key` for an act of its own: the listing `a` for an audit.
    pub(super) fn takes_itself(&self, key: char) -> bool {
        key == 'a' && self.packs.on_the_listing()
    }

    /// What `stroke` asks for here, over what `followed` keeps at `now`: on a page, the keys
    /// that scroll scroll it; where nothing is typed, `a` goes where the attention row names
    /// but on the listing, `n` opens a new run where one can be asked for and `q` goes down;
    /// the rest is what the packs make of it.
    pub(crate) fn pressed(
        &mut self,
        stroke: Stroke,
        followed: &FollowedRuns,
        now: Timestamp,
    ) -> Vec<Want> {
        if self.packs.shows_a_page() && Scroll::moves_by(stroke) {
            self.scroll.pressed(stroke);
            return Vec::new();
        }
        if !self.packs.typing() {
            match stroke {
                Stroke::Insert('a') if !self.takes_itself('a') => {
                    return attending_over_the_field(followed, now);
                }
                Stroke::Insert('n') if followed.can_ask_for_a_run() => {
                    return Want::taking(&NextStep::Run {
                        workflow: Arg::Blank,
                    });
                }
                Stroke::Insert('q') => return vec![Want::ToTheField(None)],
                _ => {}
            }
        }
        let standing = self.packs.standing();
        let next = self.packs.pressed(stroke);
        self.rewound_unless(standing);
        went(next)
    }

    /// What an answer to the stage's work `asked` does: the packs' own on the packs, and what
    /// refused or failed said over them where it was theirs.
    pub(crate) fn answered(&mut self, asked: &Operation, outcome: Outcome) -> Vec<Want> {
        let standing = self.packs.standing();
        let wants = match (outcome, asked) {
            (Outcome::Pack(outcome), _) => went(self.packs.answered(outcome)),
            (Outcome::Refused(refused), Operation::Pack(work)) => {
                self.packs.unanswered(work, refused.to_string());
                Vec::new()
            }
            (Outcome::Failed(said), Operation::Pack(work)) => {
                self.packs.unanswered(work, said);
                Vec::new()
            }
            _ => Vec::new(),
        };
        self.rewound_unless(standing);
        wants
    }

    /// What a pack's work says while it works, kept under it.
    pub(crate) fn remarked(&mut self, remark: Remark) {
        self.packs.remarked(remark);
    }

    /// What an act the packs asked to be confirmed does once it is: its work, and a pack
    /// installed from its copy shows that it is installing.
    pub(crate) fn confirmed(&mut self, operation: Operation) -> Vec<Want> {
        self.packs.confirmed(&operation);
        vec![Want::Work(operation)]
    }

    /// The ticket the performer holds a fetched pack's copy under, while its install is
    /// asked: what leaving the stage lets go.
    pub(crate) fn held(&self) -> Option<Ticket> {
        self.packs.held()
    }

    /// The work its screen says is under way: the packs' own, until it ends.
    pub(crate) fn shown_under_way(&self) -> Option<Operation> {
        self.packs.shown_under_way()
    }

    /// Whether every printable key types here: where a pack is or the ref it moves to.
    pub(crate) fn typing(&self) -> bool {
        self.packs.typing()
    }

    /// What the packs offer, each with the key that takes it here.
    pub(crate) fn offered(&self) -> Vec<Act> {
        self.packs.offered()
    }

    /// The keys help lists over what stands, `page` saying those every page answers to: on
    /// the listing, `a` an audit, nothing scrolling; on a page in its place, Enter going back
    /// where it does as Escape does, and the keys that scroll where a page stands.
    pub(crate) fn keys<'l>(&self, page: StageKeys<'l>) -> StageKeys<'l> {
        match self.packs.on_the_listing() {
            true => StageKeys {
                attends: false,
                scrolls: false,
                ..page
            },
            false => StageKeys {
                beyond: match self.packs.enter_goes_back() {
                    true => yunta_render::screen::enter_goes_back(),
                    false => Legend::new(),
                },
                scrolls: self.packs.shows_a_page(),
                ..page
            },
        }
    }

    /// Where a page standing in the listing's place stands, which no row of its screen says;
    /// none where no page stands.
    pub(crate) fn page(&self) -> Option<Scroll> {
        self.packs.shows_a_page().then_some(self.scroll)
    }

    /// What a surface laid out of the stage's region, which the keys that scroll move from.
    pub(crate) fn laid(&mut self, laid: Laid) {
        self.scroll.laid(laid);
    }

    /// What of the region a person asked to see: a page from the line it was scrolled to,
    /// the listing with the row pointed at in sight.
    fn sight(&self) -> Sight {
        match self.packs.shows_a_page() {
            true => self.scroll.sight(),
            false => Sight::following_pointer(),
        }
    }

    /// Back at the first line where what stands is no longer what stood, `before`.
    fn rewound_unless(&mut self, before: PacksStanding) {
        if self.packs.standing() != before {
            self.scroll.rewound();
        }
    }
}

/// What a page's `next` asks of the state: work, work let go, a confirmation, a copy let go,
/// back to where the packs were opened from, or leaving.
fn went(next: Next) -> Vec<Want> {
    match next {
        Next::Stays => Vec::new(),
        Next::Work(operation) => vec![Want::Work(operation)],
        Next::LetGo(operation) => vec![Want::LetGo(operation)],
        Next::Confirm(confirmation) => vec![Want::Confirm(confirmation)],
        Next::Release(ticket) => vec![Want::Release(ticket)],
        Next::Done => vec![Want::Back],
        Next::Leave => vec![Want::Leave],
    }
}

/// The measure a line asked on the page stands in: as wide as a new run's request beside its
/// panel at most, at the page's left edge.
fn question() -> Measure {
    Measure::of(WhatItTakes::QUESTION_CELLS).from_the_left()
}
