//! A long column of rows that paints the ones on show and stays where the person put it.
//!
//! GPUI's `list` holds a place by the number of its first row, so it moves when rows come and go
//! above it unless it is told which ones did. [`Roll::lay`] takes the rows as they are to be and
//! tells it, by comparing their keys with the ones it had: a row that stays keeps its height, its
//! focus and its place under the person's eyes.
//!
//! It follows its tail only while the person is there. Away from it, [`Roll::fresh`] counts what
//! came below, and a line that comes over the column pushes it down without pushing what is read
//! in it, see [`Roll::holds_its_height`].

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    canvas, px, App, Bounds, FocusHandle, FollowMode, IntoElement, ListAlignment, ListOffset,
    ListState, Pixels, SharedString, Styled, Window,
};

/// Rows this many pixels past the edge are measured ahead, so a step of the wheel or of Tab meets
/// rows whose height is known.
const AHEAD: f32 = 480.;

/// The line around a row. A card can be longer than the window, so each of its rows paints its own
/// stretch of the card's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Frame {
    None,
    Card {
        first: bool,
        last: bool,
    },
    /// Under the line a person chose, in its color.
    Chosen,
}

/// The dashed line in the gutter of a row: along what a model did that is not the one a person
/// picked. Each row paints its own stretch, from where the row above ends to where it does, so
/// the stretches read as one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Line {
    /// It comes from the row above, over the air between both.
    pub(super) comes: bool,
    pub(super) goes: Goes,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Goes {
    /// It does not go beside this row.
    #[default]
    Nowhere,
    /// Down to the end of the row.
    Down,
    /// The same, and it fades there: nothing says yet what follows.
    Fades,
}

/// One row, by a key that no other row of its column has.
#[derive(Debug, Clone)]
pub(super) struct Row<P> {
    pub(super) key: SharedString,
    /// What it is a part of: an entry of the thread, an exchange of the side chat.
    pub(super) of: SharedString,
    /// The air above it.
    pub(super) above: f32,
    /// The air below it, inside its frame.
    pub(super) below: f32,
    /// How far in it stands: what a step holds is inside the step's line.
    pub(super) inset: f32,
    pub(super) frame: Frame,
    pub(super) line: Line,
    /// The ids of what a person can press in it, in the order they are read.
    pub(super) controls: Vec<SharedString>,
    /// It begins something, so a person who is not there is told it came.
    pub(super) begins: bool,
    pub(super) piece: Rc<P>,
    /// Holds the focus of its controls, so the row is painted while one of them has it, on show
    /// or not.
    pub(super) handle: Option<FocusHandle>,
}

impl<P: PartialEq> Row<P> {
    pub(super) fn new(key: impl Into<SharedString>, of: &SharedString, piece: P) -> Self {
        Self {
            key: key.into(),
            of: of.clone(),
            above: 0.,
            below: 0.,
            inset: 0.,
            frame: Frame::None,
            line: Line::default(),
            controls: Vec::new(),
            begins: false,
            piece: Rc::new(piece),
            handle: None,
        }
    }

    pub(super) const fn above(mut self, air: f32) -> Self {
        self.above = air;
        self
    }

    pub(super) fn control(mut self, id: impl Into<SharedString>) -> Self {
        self.controls.push(id.into());
        self
    }

    fn looks_like(&self, other: &Self) -> bool {
        (Rc::ptr_eq(&self.piece, &other.piece) || self.piece == other.piece)
            && self.controls == other.controls
            && self.above.to_bits() == other.above.to_bits()
            && self.below.to_bits() == other.below.to_bits()
            && self.inset.to_bits() == other.inset.to_bits()
            && self.frame == other.frame
            && self.line == other.line
    }
}

pub(super) struct Roll<P> {
    pub(super) list: ListState,
    rows: Vec<Row<P>>,
    places: Places,
    fresh: usize,
    /// Where the column was painted last.
    stood: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// Where things are in a column. A frame asks for them many times, and a run of hours has
/// thousands of rows, so nothing goes through the rows to find one.
#[derive(Default)]
struct Places {
    /// The rows of each thing, which stand together.
    things: BTreeMap<SharedString, Range<usize>>,
    /// The row of each control, and its place among the ones of the row.
    controls: BTreeMap<SharedString, (usize, usize)>,
}

impl Places {
    fn of<P>(rows: &[Row<P>]) -> Self {
        let mut places = Self::default();
        for (at, row) in rows.iter().enumerate() {
            let thing = places.things.entry(row.of.clone()).or_insert(at..at);
            thing.end = at + 1;
            for (inside, control) in row.controls.iter().enumerate() {
                let held = places.controls.entry(control.clone());
                held.or_insert((at, inside));
            }
        }
        places
    }
}

/// How many things each part of a column had begun to say.
struct Told(BTreeMap<SharedString, usize>);

impl Told {
    fn of<'a, P: 'a>(rows: impl Iterator<Item = &'a Row<P>>) -> Self {
        let mut told = BTreeMap::new();
        for row in rows.filter(|row| row.begins) {
            *told.entry(row.of.clone()).or_default() += 1;
        }
        Self(told)
    }

    /// Whether `row` is something the person did not have. A part that comes is one thing,
    /// whatever it says, and what a person opens in one they had is not news.
    fn is_news<P>(&mut self, row: &Row<P>) -> bool {
        if !row.begins {
            return false;
        }
        match self.0.get(&row.of) {
            None => {
                self.0.insert(row.of.clone(), 1);
                true
            }
            Some(1) => false,
            Some(_) => true,
        }
    }
}

/// Rows that went from `old` and the ones that came in their place.
#[derive(Debug, PartialEq, Eq)]
struct Hunk {
    old: Range<usize>,
    new: Range<usize>,
}

/// What turns the column of keys `old` into `new`, first to last. A key that moved up is taken as
/// one that went and another that came.
fn hunks(old: &[&str], new: &[&str]) -> Vec<Hunk> {
    let place: BTreeMap<&str, usize> = old.iter().enumerate().map(|(at, key)| (*key, at)).collect();
    let mut found = Vec::new();
    let (mut from, mut came) = (0, 0);
    let mut close = |old: Range<usize>, new: Range<usize>| {
        if !old.is_empty() || !new.is_empty() {
            found.push(Hunk { old, new });
        }
    };
    for (at, key) in new.iter().enumerate() {
        let Some(held) = place.get(key).copied().filter(|held| *held >= from) else {
            continue;
        };
        close(from..held, came..at);
        from = held + 1;
        came = at + 1;
    }
    close(from..old.len(), came..new.len());
    found
}

impl<P: PartialEq> Roll<P> {
    /// An empty column. One that `follows` shows its end until the person goes elsewhere in it.
    pub(super) fn new(follows: bool) -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(AHEAD));
        if follows {
            list.set_follow_mode(FollowMode::Tail);
        }
        Self {
            list,
            rows: Vec::new(),
            places: Places::default(),
            fresh: 0,
            stood: Rc::default(),
        }
    }

    /// It goes before the list, which reads its place after it.
    pub(super) fn holds_its_height(&self) -> impl IntoElement {
        let stood = Rc::clone(&self.stood);
        let list = self.list.clone();
        let holds = move |now: Bounds<Pixels>, _: &mut Window, _: &mut App| {
            let before = stood.replace(Some(now));
            let same_rows = |before: &Bounds<Pixels>| before.size.width == now.size.width;
            if let Some(before) = before.filter(same_rows) {
                if !list.is_following_tail() {
                    list.scroll_by(now.top() - before.top());
                }
            }
        };
        canvas(holds, |_, (), _, _| {}).absolute().size_full()
    }

    pub(super) fn rows(&self) -> &[Row<P>] {
        &self.rows
    }

    pub(super) fn row(&self, at: usize) -> Option<&Row<P>> {
        self.rows.get(at)
    }

    pub(super) fn lay(&mut self, mut next: Vec<Row<P>>, cx: &App) {
        let first = self.rows.is_empty();
        let changes = {
            let old: Vec<&str> = self.rows.iter().map(|row| &*row.key).collect();
            let new: Vec<&str> = next.iter().map(|row| &*row.key).collect();
            hunks(&old, &new)
        };
        let held: BTreeMap<SharedString, Row<P>> = std::mem::take(&mut self.rows)
            .into_iter()
            .map(|row| (row.key.clone(), row))
            .collect();
        let mut anew = Vec::new();
        for (at, row) in next.iter_mut().enumerate() {
            let before = held.get(&row.key);
            row.handle = before.and_then(|before| before.handle.clone());
            if row.handle.is_none() && !row.controls.is_empty() {
                row.handle = Some(cx.focus_handle());
            }
            let Some(before) = before else {
                continue;
            };
            if before.looks_like(row) {
                row.piece = Rc::clone(&before.piece);
            } else {
                anew.push(at);
            }
        }
        let away = !self.list.is_following_tail();
        let top = self.list.logical_scroll_top().item_ix;
        let mut told = Told::of(held.values());
        for Hunk { old, new } in changes.into_iter().rev() {
            let below = old.start > top;
            let came = next.get(new).unwrap_or_default();
            if away && below && !first {
                self.fresh += came.iter().filter(|row| told.is_news(row)).count();
            }
            (self.list).splice_focusable(old, came.iter().map(|row| row.handle.clone()));
        }
        for at in anew {
            self.list.remeasure_items(at..at + 1);
        }
        self.rows = next;
        self.places = Places::of(&self.rows);
        if away {
            return;
        }
        self.fresh = 0;
        // What comes last is read from its first line, so a card taller than the column does not go
        // by it. The column follows its end again as soon as the end shows. What lands above
        // something that was there leaves the end in sight.
        let last = self.rows.iter().enumerate().rfind(|(_, row)| row.begins);
        let came = last.filter(|(_, row)| !first && !held.contains_key(&row.key));
        if let Some((came, _)) = came {
            self.go_to(came);
        }
    }

    pub(super) fn fresh(&mut self) -> usize {
        if self.list.is_following_tail() {
            self.fresh = 0;
        }
        self.fresh
    }

    pub(super) fn go_to_the_end(&mut self) {
        self.list.set_follow_mode(FollowMode::Tail);
        self.fresh = 0;
    }

    /// The height of every row changed: the letters did.
    pub(super) fn measure_again(&self) {
        self.stood.set(None);
        self.list.remeasure();
    }

    pub(super) fn first_of(&self, of: &str) -> Option<usize> {
        self.rows_of(of).map(|rows| rows.start)
    }

    /// The rows of the thing `of`, first to last.
    pub(super) fn rows_of(&self, of: &str) -> Option<Range<usize>> {
        self.places.things.get(of).cloned()
    }

    pub(super) fn place_where(&self, is_it: impl Fn(&P) -> bool) -> Option<usize> {
        self.rows.iter().position(|row| is_it(&row.piece))
    }

    pub(super) fn row_of(&self, id: &str) -> Option<usize> {
        self.row_of_control(id).map(|(at, _)| at)
    }

    pub(super) fn has_control(&self, id: &str) -> bool {
        self.row_of_control(id).is_some()
    }

    /// The rows that show, in whole or in part, as the column was laid out last.
    pub(super) fn shown(&self) -> Range<usize> {
        let view = self.list.viewport_bounds();
        let top = self.list.logical_scroll_top().item_ix;
        let laid = |at: &usize| self.list.bounds_for_item(*at);
        let from = (top..self.rows.len())
            .find(|at| laid(at).is_none_or(|row| row.bottom() > view.top()))
            .unwrap_or(self.rows.len());
        let shows = |at: &usize| laid(at).is_some_and(|row| row.top() < view.bottom());
        from..from + (from..self.rows.len()).take_while(shows).count()
    }

    /// The first control that shows, or the last one, with the row it is in.
    pub(super) fn in_sight(&self, first: bool) -> Option<(usize, SharedString)> {
        let control = |at: usize, first: bool| {
            let controls = &self.rows.get(at)?.controls;
            let control = if first {
                controls.first()
            } else {
                controls.last()
            };
            Some((at, control?.clone()))
        };
        if first {
            self.shown().find_map(|at| control(at, true))
        } else {
            self.shown().rev().find_map(|at| control(at, false))
        }
    }

    pub(super) fn go_to(&self, at: usize) {
        self.stood.set(None);
        self.list.scroll_to(ListOffset {
            item_ix: at,
            offset_in_item: px(0.),
        });
    }

    /// Scrolls the least that shows the row `at` whole. Says whether it had to.
    pub(super) fn reveal(&self, at: usize) -> bool {
        self.list.pause_following_tail();
        let shows = self.list.bounds_for_item(at).is_some_and(|row| {
            let view = self.list.viewport_bounds();
            row.top() >= view.top() && row.bottom() <= view.bottom()
        });
        if !shows {
            self.list.scroll_to_reveal_item(at);
        }
        !shows
    }

    /// The row that has the control `id`, and its place among the ones of the row.
    fn row_of_control(&self, id: &str) -> Option<(usize, usize)> {
        self.places.controls.get(id).copied()
    }

    /// The control after `id`, or before it, with the row it is in. `None` past the last one.
    pub(super) fn beside(&self, id: &str, forward: bool) -> Option<(usize, SharedString)> {
        let (at, inside) = self.row_of_control(id)?;
        let row = self.rows.get(at)?;
        let next = if forward {
            inside.checked_add(1)
        } else {
            inside.checked_sub(1)
        };
        if let Some(control) = next.and_then(|next| row.controls.get(next)) {
            return Some((at, control.clone()));
        }
        let mut others: Box<dyn Iterator<Item = (usize, &Row<P>)>> = if forward {
            Box::new(self.rows.iter().enumerate().skip(at + 1))
        } else {
            Box::new(self.rows.iter().enumerate().take(at).rev())
        };
        others.find_map(|(at, row)| {
            let control = if forward {
                row.controls.first()
            } else {
                row.controls.last()
            };
            control.map(|control| (at, control.clone()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn changes(old: &str, new: &str) -> Vec<(Range<usize>, Range<usize>)> {
        let old: Vec<&str> = old.split_whitespace().collect();
        let new: Vec<&str> = new.split_whitespace().collect();
        hunks(&old, &new)
            .into_iter()
            .map(|hunk| (hunk.old, hunk.new))
            .collect()
    }

    #[test]
    fn only_what_came_and_what_went_is_told() {
        assert_eq!(changes("a b c", "a b c"), vec![]);
        assert_eq!(changes("a b c", "a b c d"), vec![(3..3, 3..4)]);
        assert_eq!(changes("a b c", "a x c"), vec![(1..2, 1..2)]);
        assert_eq!(changes("a b c d", "a d"), vec![(1..3, 1..1)]);
        assert_eq!(changes("", "a b"), vec![(0..0, 0..2)]);
        assert_eq!(
            changes("a b c d e", "x b c y e z"),
            vec![(0..1, 0..1), (3..4, 3..4), (5..5, 5..6)]
        );
    }

    #[test]
    fn a_key_that_moved_up_goes_and_comes() {
        assert_eq!(changes("a b c", "c a b"), vec![(0..2, 0..0), (3..3, 1..3)]);
    }

    fn row(key: &str, controls: &[&str]) -> Row<&'static str> {
        let mut row = Row::new(key.to_string(), &key.to_string().into(), "words");
        row.begins = true;
        for control in controls {
            row = row.control((*control).to_string());
        }
        row
    }

    /// The place a person reads is a row, whatever comes or goes above it.
    #[gpui::test]
    fn rows_that_come_above_do_not_move_the_place(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut roll = Roll::new(true);
            roll.lay(vec![row("a", &[]), row("b", &[]), row("c", &[])], cx);
            roll.go_to(1);
            roll.lay(
                vec![row("x", &[]), row("a", &[]), row("b", &[]), row("c", &[])],
                cx,
            );
            assert_eq!(roll.list.logical_scroll_top().item_ix, 2);
            assert_eq!(roll.fresh(), 0, "what came above is behind them");
            roll.lay(
                vec![row("b", &[]), row("c", &[]), row("d", &[]), row("e", &[])],
                cx,
            );
            assert_eq!(roll.list.logical_scroll_top().item_ix, 0);
            assert_eq!(roll.fresh(), 2);
            roll.go_to_the_end();
            assert_eq!(roll.fresh(), 0);
        });
    }

    /// A card can be taller than the column, and its first line is the one that says what it asks.
    #[gpui::test]
    fn what_comes_is_read_from_its_first_line(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let part = |key: &str| {
                let mut part = row(key, &[]);
                part.begins = false;
                part
            };
            let mut roll = Roll::new(true);
            roll.lay(vec![row("a", &[]), part("a#1")], cx);
            let card = vec![
                row("a", &[]),
                part("a#1"),
                row("card", &[]),
                part("card#1"),
                part("card#2"),
            ];
            roll.lay(card, cx);
            assert_eq!(roll.list.logical_scroll_top().item_ix, 2);
        });
    }

    /// A daemon that comes back says that the run went on over the plan it goes on with. Whoever
    /// is at the end of the thread stays there.
    #[gpui::test]
    fn what_lands_above_the_last_card_leaves_the_end_in_sight(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut roll = Roll::new(true);
            roll.lay(vec![row("a", &[]), row("card", &[])], cx);
            roll.lay(vec![row("a", &[]), row("x", &[]), row("card", &[])], cx);
            assert!(roll.list.is_following_tail());
            assert_eq!(roll.fresh(), 0);
        });
    }

    /// A person who opens a step reads what it said, which was there. One at work goes on saying.
    #[gpui::test]
    fn what_a_person_opens_is_not_new(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let said = |key: &str, of: &str| {
                let mut said = row(key, &[]);
                said.of = of.to_string().into();
                said
            };
            let mut roll = Roll::new(true);
            roll.lay(vec![row("top", &[]), row("a", &[]), row("b", &[])], cx);
            roll.go_to(0);
            let open = [
                row("top", &[]),
                row("a", &[]),
                said("a#1", "a"),
                said("a#2", "a"),
            ];
            roll.lay([&open[..], &[row("b", &[])]].concat(), cx);
            assert_eq!(roll.fresh(), 0, "it was there before it was opened");
            let more = [
                said("a#3", "a"),
                row("b", &[]),
                row("c", &[]),
                said("c#1", "c"),
            ];
            roll.lay([&open[..], &more].concat(), cx);
            assert_eq!(roll.fresh(), 2, "a line of `a`, and `c` with all it says");
        });
    }

    #[gpui::test]
    fn tab_goes_through_the_controls_of_every_row(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut roll = Roll::new(false);
            roll.lay(
                vec![
                    row("a", &["one", "two"]),
                    row("b", &[]),
                    row("c", &["three"]),
                ],
                cx,
            );
            assert_eq!(roll.beside("one", true), Some((0, "two".into())));
            assert_eq!(roll.beside("two", true), Some((2, "three".into())));
            assert_eq!(roll.beside("three", true), None);
            assert_eq!(roll.beside("three", false), Some((0, "two".into())));
            assert_eq!(roll.beside("one", false), None);
        });
    }
}
