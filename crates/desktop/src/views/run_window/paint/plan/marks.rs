//! What every part of the card shares: the number of a step, a link, the words that say what
//! changed, and how far something goes back.

use gpui::{
    div, font, prelude::*, px, AnyElement, App, Context, Div, Font, FontWeight, HighlightStyle,
    Hsla, Pixels, Role, SharedString, Stateful, StrikethroughStyle, Svg,
};
use yunta_domain::id::TaskId;
use yunta_domain::plan::card::{StepRef, UndoLook, Worded};
use yunta_render::plan::card::sign;
use yunta_render::run_window::NoteOn;

use super::{control, step_name, Flow, Heard, RunWindowView, Sheet};
use crate::theme::{mono_font_family, ui_font_family, DesktopTheme};
use crate::views::components::Icon;
use crate::views::run_window::pointing::Lit;

/// Letters `size` tall in lines of `line`.
pub(super) fn letters(size: f32, line: f32, ink: Hsla, t: &DesktopTheme) -> Div {
    div()
        .text_size(t.scaled(size))
        .line_height(t.scaled(line))
        .text_color(ink)
}

/// What the widest of `texts` takes in letters `size` tall, in pixels of the design: the room of a
/// column whose rows are apart and still have to line up.
pub(super) fn widest<'t>(texts: impl IntoIterator<Item = &'t str>, size: f32, cx: &App) -> f32 {
    let system = cx.text_system();
    let in_letters_of = |family| {
        system.resolve_font(&Font {
            weight: FontWeight::SEMIBOLD,
            ..font(family)
        })
    };
    let (plain, code) = (ui_font_family(), mono_font_family());
    let (plain, code) = (in_letters_of(plain), in_letters_of(code));
    let long = |text: &str| -> f32 {
        // Code is wider than what is around it.
        let font = if text.contains('`') { code } else { plain };
        let letters = text.chars().filter(|letter| *letter != '`');
        let widths = letters.map(|letter| system.layout_width(font, px(size), letter));
        widths.map(f32::from).sum()
    };
    texts.into_iter().map(long).fold(0., f32::max).ceil()
}

pub(super) fn strong(t: &DesktopTheme) -> HighlightStyle {
    HighlightStyle {
        color: Some(t.ink_primary()),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..HighlightStyle::default()
    }
}

pub(super) fn quiet(t: &DesktopTheme) -> HighlightStyle {
    HighlightStyle {
        color: Some(t.ink_muted()),
        font_weight: Some(FontWeight::NORMAL),
        ..HighlightStyle::default()
    }
}

/// What it said before, or what did not come true.
pub(super) fn struck(t: &DesktopTheme) -> HighlightStyle {
    HighlightStyle {
        strikethrough: Some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(t.ink_muted()),
        }),
        ..quiet(t)
    }
}

/// The ink of how far something goes back.
pub(super) fn undo_ink(undo: UndoLook, t: &DesktopTheme) -> Hsla {
    match undo {
        UndoLook::Free => t.tone_success_fg(),
        UndoLook::Until => t.tone_warning_fg(),
        UndoLook::Never => t.tone_danger_fg(),
    }
}

/// How far something goes back. The words beside it say it too.
pub(super) fn undo_sign(undo: UndoLook, size: f32, t: &DesktopTheme) -> Svg {
    let sign = match undo {
        UndoLook::Never => Icon::Lock,
        UndoLook::Free | UndoLook::Until => Icon::Undo,
    };
    sign.draw(t, size, undo_ink(undo, t)).flex_none()
}

/// How wide and tall the number of a step is, with two figures.
pub(super) const NUMBER: f32 = 18.;

/// The number of a step, in the color of the drawings while a person points at that step.
pub(super) fn number(number: u32, lit: bool, t: &DesktopTheme) -> Div {
    let (ground, ink) = if lit {
        (t.data(1.), t.surface_base())
    } else {
        (t.control_active(), t.ink_primary())
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .min_w(t.scaled(NUMBER))
        .h(t.scaled(NUMBER))
        .px(t.scaled(4.))
        .rounded(t.scaled(9.))
        .bg(ground)
        .text_size(t.scaled(11.5))
        .line_height(t.scaled(18.))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .text_color(ink)
        .child(number.to_string())
}

/// The look of a word that stands after another text.
fn mark(word: Stateful<Div>, letter: f32, ink: Hsla, t: &DesktopTheme) -> Stateful<Div> {
    word.flex_none()
        .flex()
        .items_center()
        .gap(t.scaled(4.))
        .text_size(t.scaled(letter))
        .line_height(t.scaled(17.))
        .whitespace_nowrap()
        .text_color(ink)
}

/// A box that somebody who does not see the window hears as `words`, whatever is painted in it.
pub(super) fn named(id: SharedString, role: Role, words: SharedString) -> Stateful<Div> {
    let selector = id.clone();
    div()
        .id(id)
        .role(role)
        .aria_label(words)
        .debug_selector(move || selector.to_string())
}

/// Words for who does not see what is drawn, which take no room.
pub(super) fn heard_alone(id: SharedString, words: SharedString) -> Stateful<Div> {
    named(id, Role::Label, words).absolute().size(px(1.))
}

/// Before a mark, besides the space between two words.
fn before_a_mark(t: &DesktopTheme) -> Pixels {
    t.scaled(2.)
}

impl Flow {
    /// Says that this round `changed` what stands before it, when it did.
    pub(super) fn changed(self, changed: bool, sheet: &Sheet<'_>, name: &str) -> Self {
        if !changed {
            return self;
        }
        let id = sheet.id(&format!("changed:{name}"));
        let words = sign::CHANGED;
        self.pill(named(id, Role::Label, words.into()), sheet)
    }

    /// The same in what a control says already.
    pub(super) fn changed_by_its_control(self, sheet: &Sheet<'_>, name: &str) -> Self {
        self.pill(div().id(sheet.id(&format!("changed:{name}"))), sheet)
    }

    fn pill(self, pill: Stateful<Div>, sheet: &Sheet<'_>) -> Self {
        let t = sheet.t;
        let pill = mark(pill, 11.5, t.tone_accent_fg(), t)
            .px(t.scaled(6.))
            .py(t.scaled(1.))
            .rounded(t.scaled(5.))
            .bg(t.tone_accent_bg())
            .font_weight(FontWeight::SEMIBOLD)
            .child(sign::CHANGED);
        self.thing(before_a_mark(t), pill)
    }

    /// It is worse than today.
    pub(super) fn worse(self, sheet: &Sheet<'_>) -> Self {
        let t = sheet.t;
        let word = named(sheet.id("worse"), Role::Label, sign::WORSE.into());
        let word = mark(word, 12.5, t.tone_warning_fg(), t)
            .font_weight(FontWeight::MEDIUM)
            .child(sign::WORSE);
        self.thing(before_a_mark(t), word)
    }

    /// Leaving it out leaves something without protection.
    pub(super) fn leaves_a_risk(self, sheet: &Sheet<'_>) -> Self {
        let t = sheet.t;
        let words = sign::UNPROTECTED;
        let word = named(sheet.id("unprotected"), Role::Label, words.into());
        let word = mark(word, 12.5, t.tone_warning_fg(), t)
            .font_weight(FontWeight::MEDIUM)
            .child(Icon::Warning.draw(t, 12., t.tone_warning_fg()))
            .child(words);
        self.thing(before_a_mark(t), word)
    }

    /// A text that may have been another one the round before, which stands struck before it.
    pub(super) fn worded(self, worded: &Worded, sheet: &Sheet<'_>, name: &str) -> Self {
        let flow = match &worded.was {
            Some(was) => self.styled(was, struck(sheet.t)),
            None => self,
        };
        let changed = worded.changed && worded.was.is_none();
        flow.text(&worded.text).changed(changed, sheet, name)
    }
}

impl RunWindowView {
    pub(super) fn says(
        &self,
        sheet: &Sheet<'_>,
        name: &str,
        heard: Heard,
        flow: Flow,
        cx: &Context<Self>,
    ) -> Div {
        let name = control(sheet.key, &format!("says:{name}"));
        self.flow(name, heard, flow, sheet.t, cx)
    }

    /// The control `name` of the row. `None` for one the row does not have: a note nobody takes.
    pub(super) fn press(
        &mut self,
        sheet: &Sheet<'_>,
        name: &str,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let press = sheet.row.press(name)?;
        let (role, label) = (press.does.role(), press.label.clone());
        Some(self.control(&sheet.id(name), role, label, &press.does, sheet.t, cx))
    }

    /// Lights `steps` in the whole card while a person points at `on`.
    pub(super) fn lights<'s>(
        &self,
        sheet: &Sheet<'_>,
        name: &str,
        steps: impl IntoIterator<Item = &'s StepRef>,
        on: Stateful<Div>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let steps: Vec<TaskId> = steps.into_iter().map(|step| step.id.clone()).collect();
        if steps.is_empty() {
            return on;
        }
        let (row, id) = (sheet.key.clone(), sheet.id(name));
        let lit = Lit {
            entry: sheet.row.on.entry.clone(),
            steps,
        };
        on.on_hover(cx.listener(move |view, over: &bool, _, cx| {
            view.points_at_steps(&row, &id, over.then(|| lit.clone()), cx);
        }))
    }

    /// `part`, which is about `steps`, by a name no other part of the row has.
    pub(super) fn about<'s>(
        &self,
        sheet: &Sheet<'_>,
        name: &str,
        steps: impl IntoIterator<Item = &'s StepRef>,
        part: Div,
        cx: &Context<Self>,
    ) -> AnyElement {
        let name = format!("about:{name}");
        let part = part.id(sheet.id(&name));
        self.lights(sheet, &name, steps, part, cx)
            .into_any_element()
    }

    /// The number of a step, which opens it beside the card.
    pub(super) fn chip(
        &mut self,
        sheet: &Sheet<'_>,
        scope: &str,
        step: &StepRef,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        let name = step_name(scope, step);
        let lit = self.pointing.is_lit(&sheet.row.on.entry, &step.id);
        let number = number(step.number, lit, t);
        let Some(chip) = self.press(sheet, &name, cx) else {
            return number.into_any_element();
        };
        // The number is small, and what a pointer hits is not.
        let (down, across) = (t.scaled(3.), t.scaled(1.5));
        self.lights(sheet, &name, [step], chip, cx)
            .flex_none()
            .py(down)
            .my(-down)
            .px(across)
            .mx(-across)
            .rounded(t.scaled(9.))
            .child(number)
            .into_any_element()
    }

    pub(super) fn chips(
        &mut self,
        sheet: &Sheet<'_>,
        scope: &str,
        steps: &[StepRef],
        cx: &Context<Self>,
    ) -> Option<Div> {
        let chips: Vec<_> = steps
            .iter()
            .map(|step| self.chip(sheet, scope, step, cx))
            .collect();
        (!chips.is_empty()).then(|| {
            div()
                .flex()
                .items_center()
                .gap(sheet.t.scaled(3.))
                .children(chips)
        })
    }

    /// The same after a text, where a number alone reads as an amount: the word goes before it.
    pub(super) fn with_steps(
        &mut self,
        flow: Flow,
        sheet: &Sheet<'_>,
        scope: &str,
        steps: &[StepRef],
        cx: &Context<Self>,
    ) -> Flow {
        let t = sheet.t;
        let Some(chips) = self.chips(sheet, scope, steps, cx) else {
            return flow;
        };
        let word = if steps.len() > 1 { "steps" } else { "step" };
        let word = letters(12.5, 18., t.ink_muted(), t)
            .font_weight(FontWeight::NORMAL)
            .mr(t.scaled(4.))
            .whitespace_nowrap()
            .child(word);
        let named = div().flex().items_center().child(word).child(chips);
        flow.thing(t.scaled(5.), named)
    }

    /// Words that lead somewhere, among other words.
    pub(super) fn link_word(
        &mut self,
        sheet: &Sheet<'_>,
        name: &str,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let t = sheet.t;
        let press = sheet.row.press(name)?;
        if press.note.is_some() {
            return self.note_link(sheet, name, false, cx);
        }
        let shows = press.shows.clone();
        let link = self.press(sheet, name, cx)?;
        Some(
            link.flex_none()
                .rounded(t.scaled(4.))
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .underline()
                .text_color(t.tone_accent_fg())
                .text_decoration_color(t.tone_accent_fg().opacity(0.4))
                .hover(|link| link.text_decoration_color(t.tone_accent_fg()))
                .child(shows)
                .into_any_element(),
        )
    }

    /// Words that go to the box as a note, and come out of it with a second press. Its sign says
    /// that it is there, or that it `adds` something to the plan.
    pub(super) fn note_link(
        &mut self,
        sheet: &Sheet<'_>,
        name: &str,
        adds: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let t = sheet.t;
        let press = sheet.row.press(name)?;
        let ink = t.tone_accent_fg();
        let held = press.note == Some(NoteOn::Held);
        let sign = match (held, adds) {
            (true, _) => Some(Icon::Check),
            (false, true) => Some(Icon::Plus),
            (false, false) => None,
        };
        let shows = press.shows.clone();
        let link = self.press(sheet, name, cx)?;
        Some(
            link.flex_none()
                .aria_toggled(held.into())
                .flex()
                .items_center()
                .gap(t.scaled(6.))
                .min_h(t.scaled(24.))
                .px(t.scaled(6.))
                .rounded(t.scaled(6.))
                .text_size(t.scaled(12.5))
                .line_height(t.scaled(18.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink)
                .hover(|link| link.bg(t.control_highlight()))
                .children(sign.map(|sign| sign.draw(t, 14., ink).flex_none()))
                .child(div().min_w_0().child(shows))
                .into_any_element(),
        )
    }
}
