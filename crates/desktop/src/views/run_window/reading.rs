//! Where a person is in the card of a plan, which is several windows tall.
//!
//! The header of the card stays over the thread while any of the card shows, with the name of the
//! part that is read marked. A name, a link of the card and a key take the person to a part, right
//! under that header. The parts of a decision that are read in the card itself count as opened once
//! they were in front of the person.
//!
//! What shows is known only once the thread is laid out, so all of it is looked at after the list,
//! and the window is painted again only when something came out other than it was painted.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    canvas, div, point, prelude::*, px, AnyElement, App, AvailableSpace, Bounds, Context, Element,
    ElementId, GlobalElementId, InspectorElementId, LayoutId, ListState, Pixels, SharedString,
    Style, Window,
};
use yunta_domain::document::Part;
use yunta_domain::id::DecisionId;
use yunta_domain::plan::card::PlanStanding;
use yunta_render::run_window::{Action, WritingBox};

use super::paint::Names;
use super::piece::Piece;
use super::plan::{PlanRow, PlanSays};
use super::roll::Row;
use super::{RunWindowView, Side};
use crate::run_window::plan::plans;
use crate::run_window::CardPart;
use crate::theme::DesktopTheme;

/// Where a person is taken to in the thread.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Aim {
    Entry(SharedString),
    Part(CardPart),
}

impl Aim {
    /// Whether `row` is what it aims at, which is marked for a moment.
    pub(super) fn is_at(&self, row: &Row<Piece>) -> bool {
        match self {
            Self::Entry(entry) => row.of == *entry,
            Self::Part(part) => plan_of(row).is_some_and(|plan| plan.is_of(part)),
        }
    }

    /// Whether `row` is of the same thing: the entry, or the block the part is in.
    pub(super) fn holds(&self, row: &Row<Piece>) -> bool {
        match self {
            Self::Entry(_) => self.is_at(row),
            Self::Part(part) => plan_of(row).is_some_and(|plan| plan.is_of(&part.whole())),
        }
    }
}

/// How far under the header a part counts as the one that is read: a line of text.
const A_LINE: f32 = 24.;

/// How much of a part is in front of a person for them to have read it: enough to have come to it,
/// since the rest of it is a scroll away and they saw that it is there.
const IN_FRONT: f32 = 0.1;

/// Paints that a part may take to stand under the header. Rows that were never measured count as
/// nothing until they are, so the first try can land beside it.
const TRIES: u8 = 4;

/// The height of a header nobody painted yet.
const HEADER: f32 = 45.;

#[derive(Default)]
pub(super) struct Cards {
    /// The names of the parts of each header, by the key it is painted with.
    pub(super) names: BTreeMap<SharedString, Names>,
    /// The part that is read in each card, among the ones with a name.
    read: BTreeMap<SharedString, SharedString>,
    /// The part the person went to, which is the one they read until they move the thread
    /// themselves: it may be too near the end to reach the header.
    asked: Rc<RefCell<Option<CardPart>>>,
    /// How tall the header is as it was painted.
    header: Rc<Cell<Option<Pixels>>>,
    /// The parts of a decision that were already told as opened.
    told: BTreeSet<(DecisionId, &'static str)>,
    /// A part that still has to stand under the header, and the tries left.
    settles: Option<(CardPart, u8)>,
}

impl Cards {
    /// What to call when the person moves the thread by hand.
    pub(super) fn lets_go(&self) -> impl Fn() + 'static {
        let asked = Rc::clone(&self.asked);
        move || drop(asked.take())
    }

    pub(super) fn block_read(&self, entry: &SharedString) -> Option<&SharedString> {
        self.read.get(entry)
    }
}

fn plan_of(row: &Row<Piece>) -> Option<&PlanRow> {
    match &*row.piece {
        Piece::Plan(plan) => Some(plan),
        _ => None,
    }
}

/// The header of an open card. The line of a replaced one is none.
fn is_header(plan: &PlanRow) -> bool {
    matches!(&plan.says, PlanSays::Head(head) if head.folds != Some(false))
}

impl RunWindowView {
    fn header_height(&self) -> Pixels {
        let painted = self.cards.header.get();
        painted.unwrap_or_else(|| px(HEADER * self.zoom))
    }

    /// Takes the person to a part of a card, open if another round took its place.
    pub(super) fn go_to_part(&mut self, part: CardPart, cx: &mut Context<Self>) {
        self.uncover_the_thread(cx);
        let was_replaced = plans(self.entries(cx))
            .any(|plan| plan.entry == part.entry && plan.card.standing == PlanStanding::Replaced);
        if was_replaced {
            self.turn_row(&part.entry.clone().into(), true, cx);
        }
        self.goes_to = Some(Aim::Part(part));
        cx.notify();
    }

    /// Whether the thread went past the first row of `entry`, which another entry never follows.
    pub(super) fn went_past(&self, entry: &SharedString) -> bool {
        let top = self.thread.list.logical_scroll_top().item_ix;
        let here = self.thread.row(top).is_some_and(|row| row.of == *entry);
        here && self.thread.first_of(entry).is_some_and(|first| first < top)
    }

    /// The row where `part` starts: its place, else its block, else the card.
    pub(super) fn row_of_part(&self, part: &CardPart) -> Option<usize> {
        let card = self.thread.rows_of(&part.entry)?;
        let of = |part: &CardPart| {
            let row = |at: &usize| self.thread.row(*at).and_then(plan_of);
            card.clone()
                .find(|at| row(at).is_some_and(|plan| plan.is_of(part)))
        };
        let whole = || of(&part.whole());
        of(part).or_else(whole).or(Some(card.start))
    }

    /// Brings the row `at` of the card right under its header.
    pub(super) fn settle_on(&mut self, part: &CardPart, at: usize) {
        self.thread.go_to(at);
        self.thread.list.scroll_by(-self.header_height());
        self.cards.settles = Some((part.clone(), TRIES));
        self.cards.asked.replace(Some(part.clone()));
    }

    /// The header of the card the thread goes through, over the thread once it went up in it.
    pub(super) fn header_over_the_thread(
        &mut self,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let top = self.thread.list.logical_scroll_top();
        let card = self.thread.rows_of(&self.thread.row(top.item_ix)?.of)?;
        let first = self.thread.row(card.start)?;
        if !is_header(plan_of(first)?) {
            return None;
        }
        let went_up = top.item_ix > card.start || top.offset_in_item > t.scaled(first.above);
        if !went_up {
            return None;
        }
        let last = card.end - 1;
        let first = first.clone();
        let header = self.plan_header_over(&first, t, cx)?;
        let list = self.thread.list.clone();
        let header = div()
            .w_full()
            .flex()
            .justify_center()
            .px(t.scaled(self.gutter(Side::Thread)))
            .child(header);
        Some(
            div()
                .absolute()
                .inset_0()
                .overflow_hidden()
                .child(Pushed {
                    header: header.into_any_element(),
                    list,
                    last,
                })
                .into_any_element(),
        )
    }

    /// Keeps the height of the header it is painted in.
    pub(super) fn measures_the_header(&self) -> impl IntoElement {
        let height = Rc::clone(&self.cards.header);
        let measures = move |bounds: Bounds<Pixels>, _: &mut Window, _: &mut App| {
            height.set(Some(bounds.size.height));
        };
        canvas(measures, |_, (), _, _| {}).absolute().size_full()
    }

    /// Looks at what shows, once the thread is laid out.
    pub(super) fn looks_at_what_shows(&self, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let looks = move |_: Bounds<Pixels>, _: &mut Window, cx: &mut App| {
            cx.defer(move |cx| {
                // best-effort: a window that closed shows nothing.
                let _ = view.update(cx, |view, cx| {
                    let settled = view.settles();
                    let another = view.finds_the_part_that_is_read();
                    if settled {
                        // What goes by on the way to a part is read by nobody.
                        view.tells_what_was_read(cx);
                    }
                    if !settled || another {
                        cx.notify();
                    }
                });
            });
        };
        canvas(looks, |_, (), _, _| {}).absolute()
    }

    /// Moves the thread until the part the person went to stands under the header, or the thread
    /// ends. Says whether it was there already.
    fn settles(&mut self) -> bool {
        let Some((part, tries)) = self.cards.settles.take() else {
            return true;
        };
        let Some(row) = self.row_of_part(&part) else {
            return true;
        };
        let list = &self.thread.list;
        let under = list.viewport_bounds().top() + self.header_height();
        let Some(bounds) = list.bounds_for_item(row) else {
            // Going up by the header went by every row over it that nobody measured, and the part is
            // out of sight. With the part at the top, the rows over it are measured.
            if tries > 0 {
                self.thread.go_to(row);
                self.cards.settles = Some((part, tries - 1));
            }
            return tries == 0;
        };
        let away = bounds.top() - under;
        let is_there = away.abs() < px(1.) || (away > px(0.) && self.is_at_the_end());
        if is_there || tries == 0 {
            return true;
        }
        list.scroll_by(away);
        self.cards.settles = Some((part, tries - 1));
        false
    }

    fn is_at_the_end(&self) -> bool {
        let list = &self.thread.list;
        let last = self.thread.rows().len().saturating_sub(1);
        let bounds = list.bounds_for_item(last);
        bounds.is_some_and(|last| last.bottom() <= list.viewport_bounds().bottom() + px(2.))
    }

    /// Marks the part a person reads of each card that shows. Says whether it is another one.
    fn finds_the_part_that_is_read(&mut self) -> bool {
        let found: BTreeMap<_, _> = (self.cards_in_sight().into_iter())
            .filter_map(|card| self.part_read_in(card))
            .collect();
        let another = self.cards.read != found;
        self.cards.read = found;
        another
    }

    /// The rows of each open card that shows.
    fn cards_in_sight(&self) -> Vec<Range<usize>> {
        let shown = self.thread.shown();
        let mut cards = Vec::new();
        let mut at = shown.start;
        while at < shown.end {
            let of = self.thread.row(at).map(|row| &row.of);
            let Some(rows) = of.and_then(|of| self.thread.rows_of(of)) else {
                break;
            };
            at = rows.end.max(at + 1);
            let first = self.thread.row(rows.start).and_then(plan_of);
            if first.is_some_and(is_header) {
                cards.push(rows);
            }
        }
        cards
    }

    /// The part with a name a person reads of `card`, by the entry of it: the one they went to
    /// while it shows, else the last one that starts over a line under the header.
    fn part_read_in(&self, card: Range<usize>) -> Option<(SharedString, SharedString)> {
        let list = &self.thread.list;
        let view = list.viewport_bounds();
        let line = view.top() + self.header_height() + px(A_LINE * self.zoom);
        let top = list.logical_scroll_top().item_ix;
        let first = self.thread.row(card.start).and_then(plan_of)?;
        let PlanSays::Head(head) = &first.says else {
            return None;
        };
        let entry = &first.on.entry;
        let asked = self.cards.asked.borrow();
        let asked = asked.as_ref().filter(|asked| asked.entry == **entry);
        // A part with no name of its own is read under the name before it.
        let mut named = &head.index.first()?.0;
        let mut read = named;
        for at in card.skip(1) {
            let plan = self.thread.row(at).and_then(plan_of);
            let Some(block) = plan.and_then(|plan| plan.block.as_ref()) else {
                continue;
            };
            if block != named && head.index.iter().any(|(name, _)| name == block) {
                named = block;
            }
            // What went up out of the column was read before what shows.
            if at < top {
                read = named;
                continue;
            }
            let starts = list.bounds_for_item(at).map(|row| row.top());
            let Some(starts) = starts.filter(|starts| *starts < view.bottom()) else {
                break;
            };
            if asked.is_some_and(|asked| asked.block == **block) {
                read = named;
                break;
            }
            if starts <= line {
                read = named;
            }
        }
        Some((entry.clone(), read.clone()))
    }

    /// Tells the run which parts of its decision a person had in front of them.
    fn tells_what_was_read(&mut self, cx: &mut Context<Self>) {
        let Some(window) = self.screen(cx).map(|screen| &screen.window) else {
            return;
        };
        let Some(decision) = window.decision_in_the_box().cloned() else {
            return;
        };
        let Some(document) = window.plan_of(&decision).cloned() else {
            return;
        };
        // An answer that was signed takes the thread to its end, past parts nobody had read when
        // they gave it.
        let box_shows = window.writing_box(self.store.read(cx).clock.now());
        if matches!(box_shows, WritingBox::Confirming(it) if it.sending) {
            return;
        }
        let places = window.places(&decision).into_iter();
        let unopened: BTreeSet<_> = places
            .filter(|place| !place.opened)
            .map(|place| place.id)
            .collect();
        let shown = self.thread.shown().filter_map(|at| self.thread.row(at));
        let of_it = shown
            .filter_map(plan_of)
            .filter(|plan| plan.on.document == document);
        let mut read = BTreeSet::new();
        for plan in of_it {
            let Some((place, block)) = plan.reads.zip(plan.block.as_ref()) else {
                continue;
            };
            let waits = unopened.contains(place) && !read.contains(place);
            if waits && self.is_in_front(&plan.on.entry, block) {
                read.insert(place);
            }
        }
        for place in read {
            let Ok(part) = Part::parse(place) else {
                continue;
            };
            if self.cards.told.insert((decision.clone(), place)) {
                let document = Some(document.clone());
                self.act(Action::Opened { part, document }, cx);
            }
        }
    }

    /// Whether enough of a block shows to have read it, of what is laid out of it.
    fn is_in_front(&self, entry: &SharedString, block: &SharedString) -> bool {
        let list = &self.thread.list;
        let view = list.viewport_bounds();
        let covered = if self.went_past(entry) {
            self.header_height()
        } else {
            px(0.)
        };
        let from = view.top() + covered;
        let (mut shows, mut whole) = (px(0.), px(0.));
        for at in self.thread.rows_of(entry).unwrap_or_default() {
            let plan = self.thread.row(at).and_then(plan_of);
            let of_it = plan.is_some_and(|plan| plan.block.as_ref() == Some(block));
            let Some(bounds) = of_it.then(|| list.bounds_for_item(at)).flatten() else {
                continue;
            };
            whole += bounds.size.height;
            let (top, bottom) = (bounds.top().max(from), bounds.bottom().min(view.bottom()));
            shows += (bottom - top).max(px(0.));
        }
        whole > px(0.) && shows >= whole * IN_FRONT
    }
}

/// The header over the thread, pushed up by the end of its card. Where that end is is known only
/// once the list was laid out, in the same paint.
struct Pushed {
    header: AnyElement,
    list: ListState,
    /// The last row of the card.
    last: usize,
}

impl Element for Pushed {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = gpui::relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let room = gpui::size(
            AvailableSpace::Definite(bounds.size.width),
            AvailableSpace::MinContent,
        );
        let height = self.header.layout_as_root(room, window, cx).height;
        let ends = self.list.bounds_for_item(self.last);
        let up = ends.map_or(px(0.), |last| {
            (bounds.top() + height - last.bottom()).max(px(0.))
        });
        let origin = point(bounds.left(), bounds.top() - up);
        self.header.prepaint_at(origin, window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.header.paint(window, cx);
    }
}
