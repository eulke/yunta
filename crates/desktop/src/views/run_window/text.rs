//! What agents and people wrote, as text a person can select and copy.
//!
//! A long talk is painted in parts, so a selection can start in one part and end in another:
//! [`Spot`] says which text a part is of and which place it has in it. GPUI's own
//! `InteractiveText` selects nothing.
//!
//! A text with something to press among its words is a [`Flow`].
//!
//! Only line breaks and `code` are painted. An agent reads what anybody put in the repository, so
//! a link or an image of its own could take the reader somewhere else.

mod flow;

pub(super) use flow::{Flow, Heard, Stretch};

use std::collections::BTreeMap;
use std::ops::Range;

use gpui::{
    combine_highlights, div, prelude::*, ClipboardItem, Context, Div, HighlightStyle, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, Point, Role, SharedString, Stateful, StyledText,
};

use super::paint::relay::room_for;
use super::piece::Byline;
use super::RunWindowView;
use crate::theme::{mono_font_family, DesktopTheme};

/// Where the words of an agent that goes on end.
const CARET: &str = "▍";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Spot {
    pub(super) text: SharedString,
    pub(super) part: usize,
}

impl Spot {
    pub(super) fn whole(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            part: 0,
        }
    }

    fn id(&self) -> SharedString {
        format!("{}#{}", self.text, self.part).into()
    }
}

/// What stands after the last word of a text. None of it is a letter of the text: nobody copies it
/// or hears it there.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct End<'a> {
    /// Its agent writes on, so it ends in a caret.
    pub(super) goes_on: bool,
    /// Who wrote it, whose name is painted over the room it takes here.
    pub(super) by: Option<&'a Byline>,
}

/// Letters that take their room and show nothing. A color with no ink does not say that: a style
/// mixes its color with the one under it.
fn unseen() -> HighlightStyle {
    HighlightStyle {
        fade_out: Some(1.),
        ..HighlightStyle::default()
    }
}

fn selected_look(t: &DesktopTheme) -> HighlightStyle {
    HighlightStyle {
        background_color: Some(t.control_selected()),
        ..HighlightStyle::default()
    }
}

fn code_look(t: &DesktopTheme) -> HighlightStyle {
    HighlightStyle {
        color: Some(t.ink_primary()),
        ..HighlightStyle::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Words {
    pub(super) plain: SharedString,
    code: Vec<Range<usize>>,
}

impl Words {
    /// `text` as it is, backticks included.
    pub(super) fn plain(text: impl Into<SharedString>) -> Self {
        Self {
            plain: text.into(),
            code: Vec::new(),
        }
    }

    /// The same, in the letters of code.
    pub(super) fn code(text: impl Into<SharedString>) -> Self {
        let plain: SharedString = text.into();
        let whole = 0..plain.len();
        Self {
            plain,
            code: vec![whole],
        }
    }

    /// `text` with what stands between two backticks of a line as code, without them.
    pub(super) fn coded(text: &str) -> Self {
        let mut plain = String::with_capacity(text.len());
        let mut code = Vec::new();
        let mut rest = text;
        while let Some((before, after)) = rest.split_once('`') {
            plain.push_str(before);
            match after.split_once('`') {
                Some((inside, next)) if !inside.is_empty() && !inside.contains('\n') => {
                    let from = plain.len();
                    plain.push_str(inside);
                    code.push(from..plain.len());
                    rest = next;
                }
                _ => {
                    plain.push('`');
                    rest = after;
                }
            }
        }
        plain.push_str(rest);
        Self {
            plain: plain.into(),
            code,
        }
    }
}

/// `text` as somebody reads it, its code in the letters of code. For the words of a control or of
/// a heading, which nobody selects.
pub(super) fn with_code(text: &str, t: &DesktopTheme) -> (SharedString, StyledText) {
    let words = Words::coded(text);
    let code = code_look(t);
    let fonts = (words.code.iter()).map(|range| (range.clone(), mono_font_family()));
    let painted = StyledText::new(words.plain.clone())
        .with_highlights(words.code.iter().map(|range| (range.clone(), code)))
        .with_font_family_overrides(fonts);
    (words.plain, painted)
}

#[derive(Debug, Clone)]
pub(super) struct Selection {
    text: SharedString,
    /// The part and the byte in it where the person began, and where they are.
    from: (usize, usize),
    to: (usize, usize),
    /// The parts the pointer went over.
    parts: BTreeMap<usize, SharedString>,
    /// The button is still down.
    picks: bool,
}

impl Selection {
    fn ends(&self) -> ((usize, usize), (usize, usize)) {
        if self.from <= self.to {
            (self.from, self.to)
        } else {
            (self.to, self.from)
        }
    }

    fn within(&self, spot: &Spot, len: usize) -> Option<Range<usize>> {
        let (from, to) = self.ends();
        if self.text != spot.text || !(from.0..=to.0).contains(&spot.part) {
            return None;
        }
        let start = if spot.part == from.0 { from.1 } else { 0 };
        let end = if spot.part == to.0 { to.1 } else { len };
        (start < end).then_some(start..end.min(len))
    }

    fn is_empty(&self) -> bool {
        self.from == self.to
    }
}

fn word_at(text: &str, at: usize) -> Range<usize> {
    let part_of_a_word = |c: char| c.is_alphanumeric() || c == '_';
    let before = text.get(..at).unwrap_or_default();
    let after = text.get(at..).unwrap_or_default();
    let start = (before.char_indices().rev())
        .take_while(|(_, c)| part_of_a_word(*c))
        .last()
        .map_or(at, |(start, _)| start);
    let end = (after.char_indices())
        .find(|(_, c)| !part_of_a_word(*c))
        .map_or(text.len(), |(end, _)| at + end);
    start..end
}

fn line_at(text: &str, at: usize) -> Range<usize> {
    let before = text.get(..at).unwrap_or_default();
    let after = text.get(at..).unwrap_or_default();
    let start = before.rfind('\n').map_or(0, |found| found + 1);
    let end = after.find('\n').map_or(text.len(), |found| at + found);
    start..end
}

impl RunWindowView {
    pub(super) fn text(
        &self,
        spot: &Spot,
        words: &Words,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        self.written(spot, words, End::default(), t, cx)
    }

    /// The same, with what `after` says at its end.
    pub(super) fn written(
        &self,
        spot: &Spot,
        words: &Words,
        after: End,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.selected_of(spot, &words.plain);
        let (fill, code) = (selected_look(t), code_look(t));
        let end = words.plain.len();
        let caret = if after.goes_on { CARET } else { "" };
        let room = after.by.map(room_for).unwrap_or_default();
        let writing = HighlightStyle {
            color: Some(t.tone_accent_fg()),
            ..HighlightStyle::default()
        };
        let writes = end..end + caret.len();
        let signs = writes.end..writes.end + room.len();
        let at_the_end = [(writes, writing), (signs, unseen())];
        let at_the_end = at_the_end
            .into_iter()
            .filter(|(range, _)| !range.is_empty());
        let highlights = combine_highlights(
            (words.code.iter().map(|range| (range.clone(), code))).chain(at_the_end),
            selected.map(|range| (range, fill)),
        );
        let fonts = (words.code.iter()).map(|range| (range.clone(), mono_font_family()));
        let painted = if caret.is_empty() && room.is_empty() {
            words.plain.clone()
        } else {
            format!("{}{caret}{room}", words.plain).into()
        };
        let styled = StyledText::new(painted)
            .with_highlights(highlights)
            .with_font_family_overrides(fonts);
        let layout = styled.layout().clone();
        let at = move |position| match layout.index_for_position(position) {
            Ok(at) | Err(at) => at.min(end),
        };
        self.selects(spot, &words.plain, at, cx)
            .role(Role::Label)
            .aria_label(words.plain.clone())
            .child(styled)
    }

    /// What of `text` is selected.
    fn selected_of(&self, spot: &Spot, text: &str) -> Option<Range<usize>> {
        let range = self.selection.as_ref()?.within(spot, text.len())?;
        let is_whole = text.is_char_boundary(range.start) && text.is_char_boundary(range.end);
        is_whole.then_some(range)
    }

    /// The ground of `text`, where a person selects its words. `at` says which byte is where.
    fn selects(
        &self,
        spot: &Spot,
        text: &SharedString,
        at: impl Fn(Point<Pixels>) -> usize + Clone + 'static,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let at_down = at.clone();
        let (down, over) = (spot.clone(), spot.clone());
        let (text_down, text_over) = (text.clone(), text.clone());
        let selector = spot.id();
        div()
            .id(spot.id())
            .debug_selector(move || selector.to_string())
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                    let at = at_down(event.position);
                    view.begin_selection(&down, &text_down, at, event);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |view, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left)
                    && view.extend_selection(&over, &text_over, at(event.position))
                {
                    cx.notify();
                }
            }))
    }

    pub(super) fn has_selected_words(&self) -> bool {
        self.selection.as_ref().is_some_and(|held| !held.is_empty())
    }

    /// The words a person selected of a text of the row `row`. `None` when they selected none of
    /// it.
    pub(super) fn selected_in(&self, row: &str) -> Option<String> {
        let selection = self.selection.as_ref().filter(|held| !held.is_empty())?;
        let of_row = selection.text.strip_prefix(row)?;
        if !of_row.starts_with('#') {
            return None;
        }
        let words = self.selected_words(selection);
        let words = words.trim();
        (!words.is_empty()).then(|| words.to_string())
    }

    fn begin_selection(
        &mut self,
        spot: &Spot,
        text: &SharedString,
        at: usize,
        event: &MouseDownEvent,
    ) {
        if event.modifiers.shift && self.selection.is_some() {
            if let Some(selection) = &mut self.selection {
                selection.picks = true;
            }
            if self.extend_selection(spot, text, at) {
                return;
            }
        }
        let range = match event.click_count {
            0 | 1 => at..at,
            2 => word_at(text, at),
            _ => line_at(text, at),
        };
        self.selection = Some(Selection {
            text: spot.text.clone(),
            from: (spot.part, range.start),
            to: (spot.part, range.end),
            parts: BTreeMap::from([(spot.part, text.clone())]),
            picks: event.click_count <= 1,
        });
    }

    /// Says whether the selection changed.
    fn extend_selection(&mut self, spot: &Spot, text: &SharedString, at: usize) -> bool {
        let Some(selection) = &mut self.selection else {
            return false;
        };
        let to = (spot.part, at);
        if !selection.picks || selection.text != spot.text || selection.to == to {
            return false;
        }
        selection.to = to;
        selection.parts.insert(spot.part, text.clone());
        true
    }

    /// The button went up: what is selected stays.
    pub(super) fn end_selection(&mut self) {
        if let Some(selection) = &mut self.selection {
            selection.picks = false;
            if selection.is_empty() {
                self.selection = None;
            }
        }
    }

    /// Puts what is selected in the clipboard. Says whether anything was.
    pub(super) fn copy_selection(&self, cx: &mut Context<Self>) -> bool {
        let Some(selection) = self.selection.as_ref().filter(|held| !held.is_empty()) else {
            return false;
        };
        Self::copy(self.selected_words(selection), cx);
        true
    }

    fn selected_words(&self, selection: &Selection) -> String {
        let (from, to) = selection.ends();
        let copied: Vec<String> = (from.0..=to.0)
            .filter_map(|part| {
                let text = (selection.parts.get(&part).cloned())
                    .or_else(|| self.part_of_a_text(&selection.text, part))?;
                let spot = Spot {
                    text: selection.text.clone(),
                    part,
                };
                match selection.within(&spot, text.len()) {
                    Some(range) => text.get(range).map(str::to_string),
                    // A blank line between two that are selected.
                    None => (from.0 < part && part < to.0).then(String::new),
                }
            })
            .collect();
        copied.join("\n")
    }

    pub(super) fn copy(text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
}

#[cfg(test)]
mod tests {
    use gpui::TextStyle;

    use super::*;

    #[test]
    fn code_loses_its_backticks_and_a_lone_one_stays() {
        let words = Words::coded("run `cargo test`, not `this\nor` that");
        assert_eq!(&*words.plain, "run cargo test, not `this\nor` that");
        assert_eq!(words.code, vec![4..14]);
    }

    #[test]
    fn a_selection_reads_the_same_from_both_ends() {
        let spot = |part| Spot {
            text: "talk".into(),
            part,
        };
        let selection = |from, to| Selection {
            text: "talk".into(),
            from,
            to,
            parts: BTreeMap::new(),
            picks: false,
        };
        for held in [selection((0, 4), (2, 3)), selection((2, 3), (0, 4))] {
            assert_eq!(held.within(&spot(0), 10), Some(4..10));
            assert_eq!(held.within(&spot(1), 5), Some(0..5));
            assert_eq!(held.within(&spot(2), 9), Some(0..3));
            assert_eq!(held.within(&spot(3), 9), None);
        }
    }

    #[test]
    fn a_double_click_takes_a_word_and_a_triple_one_a_line() {
        let text = "let max_delay = 30;\nnext";
        assert_eq!(text.get(word_at(text, 6)), Some("max_delay"));
        assert_eq!(text.get(line_at(text, 6)), Some("let max_delay = 30;"));
    }

    #[test]
    fn the_room_for_a_name_shows_no_ink() {
        let words = TextStyle::default();
        assert!(!words.color.is_transparent());
        assert!(words.highlight(unseen()).color.is_transparent());
    }
}
