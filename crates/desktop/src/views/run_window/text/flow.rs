//! Text with small things among its words: the number of a step, a link, a mark.
//!
//! GPUI breaks a text in lines and knows nothing of what stands inside one, and a row of texts and
//! things breaks between them and never within, so a sentence with a number in it would lose its
//! shape. A [`Flow`] lays each thing out first, leaves as much room for it in the text as it is
//! wide, in spaces that never break, and paints it where the text put that room.
//!
//! The room is no letter of the text: nobody hears it, selects it or copies it. [`Room`] turns the
//! places of what is painted into places of the words.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    combine_highlights, div, point, prelude::*, px, AnyElement, App, AvailableSpace, Bounds,
    Context, Div, Element, ElementId, GlobalElementId, HighlightStyle, InspectorElementId,
    LayoutId, Pixels, Point, Role, SharedString, Size, StyledText, TextLayout, Window,
};

use super::{selected_look, Spot, Words};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::run_window::RunWindowView;

/// A space no line breaks at.
const ROOM: char = '\u{a0}';

/// The most of them one thing takes. More is wider than any column, so its letters say no width.
const MOST_ROOM: usize = 400;

/// What a thing is laid out in: it is as wide as it needs.
const FREE: Size<AvailableSpace> = Size {
    width: AvailableSpace::MaxContent,
    height: AvailableSpace::MinContent,
};

/// What a text is to somebody who hears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::views::run_window) enum Heard {
    Text,
    /// A heading of this level.
    Heading(usize),
    /// The control it is painted in says it.
    ByItsControl,
}

/// A thing that stands before the byte `at` of the words.
struct Thing {
    at: usize,
    /// The air before it, besides the space between two words.
    gap: Pixels,
    element: AnyElement,
}

#[derive(Default)]
pub(in crate::views::run_window) struct Flow {
    words: String,
    /// What a sign of it says, for who does not see the sign.
    unseen: Option<&'static str>,
    looks: Vec<(Range<usize>, HighlightStyle)>,
    code: Vec<Range<usize>>,
    things: Vec<Thing>,
}

impl Flow {
    /// `text` with its code as code, a word apart from what stands before it.
    pub(in crate::views::run_window) fn text(self, text: &str) -> Self {
        self.styled(text, HighlightStyle::default())
    }

    /// The same, in a look of its own.
    pub(in crate::views::run_window) fn styled(mut self, text: &str, look: HighlightStyle) -> Self {
        let words = Words::coded(text);
        if words.plain.is_empty() {
            return self;
        }
        if !self.words.is_empty() || !self.things.is_empty() {
            self.words.push(' ');
        }
        let from = self.words.len();
        self.words.push_str(&words.plain);
        if look != HighlightStyle::default() {
            self.looks.push((from..self.words.len(), look));
        }
        let code = words.code.into_iter();
        self.code
            .extend(code.map(|range| from + range.start..from + range.end));
        self
    }

    /// Puts `element` after what there is, with `gap` more than a space before it.
    pub(in crate::views::run_window) fn thing(
        mut self,
        gap: Pixels,
        element: impl IntoElement,
    ) -> Self {
        self.things.push(Thing {
            at: self.words.len(),
            gap,
            element: element.into_any_element(),
        });
        self
    }

    /// Says `words` to who does not see the sign that says them.
    pub(in crate::views::run_window) const fn unseen(mut self, words: &'static str) -> Self {
        self.unseen = Some(words);
        self
    }

    pub(in crate::views::run_window) fn words(&self) -> SharedString {
        self.words.clone().into()
    }
}

/// The room a thing takes, inside what is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Room {
    /// The byte of the words it stands before.
    at: usize,
    /// The bytes it adds: the space before it, where the words have none, and its own.
    space: usize,
    long: usize,
}

impl Room {
    /// Where its own room starts in what is painted, after `before` bytes of other ones.
    const fn start(self, before: usize) -> usize {
        self.at + before + self.space
    }
}

/// The byte of the words that the byte `at` of what is painted stands for.
fn read_at(at: usize, rooms: &[Room]) -> usize {
    let mut before = 0;
    for room in rooms {
        let start = room.at + before;
        if at <= start {
            break;
        }
        if at < start + room.long {
            return room.at;
        }
        before += room.long;
    }
    at - before
}

/// Where a stretch of the words is in what is painted, with the rooms inside it and none at its
/// ends.
fn painted_as(range: &Range<usize>, rooms: &[Room]) -> Range<usize> {
    let before = |is_before: &dyn Fn(&Room) -> bool| -> usize {
        let rooms = rooms.iter().filter(|room| is_before(room));
        rooms.map(|room| room.long).sum()
    };
    let start = range.start + before(&|room| room.at <= range.start);
    let end = range.end + before(&|room| room.at < range.end);
    start..end.max(start)
}

/// The words as they are painted, and the rooms in them.
struct LaidWords {
    layout: TextLayout,
    rooms: Vec<Room>,
}

/// What the text says once it is laid out, for who presses on it.
#[derive(Clone, Default)]
struct Laid(Rc<RefCell<Option<LaidWords>>>);

impl Laid {
    fn read(&self, position: Point<Pixels>) -> usize {
        let laid = self.0.borrow();
        let Some(LaidWords { layout, rooms }) = laid.as_ref() else {
            return 0;
        };
        match layout.index_for_position(position) {
            Ok(at) | Err(at) => read_at(at, rooms),
        }
    }
}

struct Flowing {
    flow: Flow,
    selected: Option<Range<usize>>,
    fill: HighlightStyle,
    laid: Laid,
    /// The width of [`ROOM`], once it is known.
    room: Pixels,
}

impl Flowing {
    fn styled(&self, rooms: &[Room]) -> StyledText {
        let mut painted = String::with_capacity(self.flow.words.len());
        let mut from = 0;
        for room in rooms {
            painted.push_str(self.flow.words.get(from..room.at).unwrap_or_default());
            painted.extend(std::iter::repeat_n(' ', room.space));
            let own = (room.long - room.space) / ROOM.len_utf8();
            painted.extend(std::iter::repeat_n(ROOM, own));
            from = room.at;
        }
        painted.push_str(self.flow.words.get(from..).unwrap_or_default());
        let at = |range: &Range<usize>| painted_as(range, rooms);
        let looks = self
            .flow
            .looks
            .iter()
            .map(|(range, look)| (at(range), *look));
        // Code has the ink of the text it is in. The font below changes only where a look starts.
        let code = self.flow.code.iter();
        let code = code.map(|range| (at(range), HighlightStyle::default()));
        let looks: Vec<_> = combine_highlights(looks, code).collect();
        let selected = self.selected.iter().map(|range| (at(range), self.fill));
        let looks: Vec<_> = combine_highlights(looks, selected).collect();
        let fonts: Vec<_> = (self.flow.code.iter())
            .map(|range| (at(range), mono_font_family()))
            .collect();
        StyledText::new(painted)
            .with_highlights(looks)
            .with_font_family_overrides(fonts)
    }
}

/// The width of [`ROOM`] in the letters that are painted here.
fn width_of_room(window: &Window) -> Pixels {
    let style = window.text_style();
    let letter = style.font_size.to_pixels(window.rem_size());
    let font = window.text_system().resolve_font(&style.font());
    let width = window.text_system().advance(font, letter, ROOM);
    let width = width.map_or(px(0.), |size| size.width);
    // A face with no such letter leaves the width of a space, about a quarter of its size.
    if width > px(0.) {
        width
    } else {
        letter * 0.25
    }
}

impl Element for Flowing {
    type RequestLayoutState = StyledText;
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.room = width_of_room(window);
        let mut rooms = Vec::with_capacity(self.flow.things.len());
        for thing in &mut self.flow.things {
            let wide = thing.gap + thing.element.layout_as_root(FREE, window, cx).width;
            let own = ((wide / self.room).ceil() as usize).min(MOST_ROOM);
            let before = self.flow.words.get(..thing.at).unwrap_or_default();
            let space = usize::from(!before.is_empty() && !before.ends_with(' '));
            rooms.push(Room {
                at: thing.at,
                space,
                long: space + own * ROOM.len_utf8(),
            });
        }
        let mut styled = self.styled(&rooms);
        *self.laid.0.borrow_mut() = Some(LaidWords {
            layout: styled.layout().clone(),
            rooms,
        });
        let (layout, ()) = styled.request_layout(None, None, window, cx);
        (layout, styled)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        styled: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        styled.prepaint(None, None, bounds, &mut (), window, cx);
        let laid = self.laid.0.borrow();
        let Some(LaidWords { layout, rooms }) = laid.as_ref() else {
            return;
        };
        let line = layout.line_height();
        let mut before = 0;
        for (thing, room) in self.flow.things.iter_mut().zip(rooms) {
            // The end of the first letter of the room, since its start can be the end of the line
            // above.
            let first = room.start(before) + ROOM.len_utf8();
            before += room.long;
            let Some(place) = layout.position_for_index(first) else {
                continue;
            };
            let from = place.x - self.room;
            // What starts a line has nothing before it to stand apart from.
            let gap = if from - bounds.left() < px(1.) {
                px(0.)
            } else {
                thing.gap
            };
            let tall = thing.element.layout_as_root(FREE, window, cx).height;
            let origin = point(from + gap, place.y + (line - tall) / 2.);
            thing.element.prepaint_at(origin, window, cx);
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        styled: &mut Self::RequestLayoutState,
        (): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        styled.paint(None, None, bounds, &mut (), &mut (), window, cx);
        for thing in &mut self.flow.things {
            thing.element.paint(window, cx);
        }
    }
}

impl RunWindowView {
    /// `flow` as the text `name`, which a person selects in and hears as `heard`.
    pub(in crate::views::run_window) fn flow(
        &self,
        name: impl Into<SharedString>,
        heard: Heard,
        flow: Flow,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Div {
        let spot = Spot::whole(name);
        let words = flow.words();
        let laid = Laid::default();
        let selected = self.selected_of(&spot, &words);
        let ground = (heard != Heard::ByItsControl && !words.is_empty()).then(|| {
            let laid = laid.clone();
            let at = move |position| laid.read(position);
            let ground = self.selects(&spot, &words, at, cx).absolute().inset_0();
            let ground = ground.aria_label(words.clone());
            let ground =
                ground.when_some(flow.unseen, |ground, says| ground.aria_description(says));
            match heard {
                Heard::Heading(level) => ground.role(Role::Heading).aria_level(level),
                Heard::Text | Heard::ByItsControl => ground.role(Role::Label),
            }
        });
        let flowing = Flowing {
            flow,
            selected,
            fill: selected_look(t),
            laid,
            room: px(0.),
        };
        div().relative().min_w_0().children(ground).child(flowing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Risk` with a thing after it that takes three rooms, and `then` with one that takes one.
    const ROOMS: [Room; 2] = [
        Room {
            at: 4,
            space: 1,
            long: 7,
        },
        Room {
            at: 9,
            space: 1,
            long: 3,
        },
    ];

    #[test]
    fn what_is_painted_reads_as_the_words_without_the_rooms() {
        // `Risk` + room + ` then` + room.
        assert_eq!(read_at(2, &ROOMS), 2);
        assert_eq!(read_at(4, &ROOMS), 4);
        assert_eq!(read_at(8, &ROOMS), 4, "inside the room");
        assert_eq!(read_at(11, &ROOMS), 4, "past it");
        assert_eq!(read_at(13, &ROOMS), 6);
        assert_eq!(read_at(19, &ROOMS), 9);
    }

    #[test]
    fn a_look_takes_the_rooms_inside_it_and_none_beside_it() {
        assert_eq!(painted_as(&(0..4), &ROOMS), 0..4);
        assert_eq!(painted_as(&(0..9), &ROOMS), 0..16);
        assert_eq!(painted_as(&(5..9), &ROOMS), 12..16);
    }

    #[test]
    fn what_follows_another_text_is_a_word_apart() {
        let flow = Flow::default().text("Waits `30 s`.").text("Then it stops");
        assert_eq!(&*flow.words(), "Waits 30 s. Then it stops");
        assert_eq!(flow.code, vec![6..10]);
        assert_eq!(Flow::default().text("").words().len(), 0);
    }
}
