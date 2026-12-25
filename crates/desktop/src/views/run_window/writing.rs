//! The box at the bottom of the window, where a person writes to the run, answers it and signs.
//! It is one box at every moment: only what stands around its text changes.
//!
//! A press on a button of the box leaves the focus in its text, so a person can go on writing.

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::{
    canvas, div, prelude::*, relative, AnyElement, App, Context, Div, Entity, Focusable,
    FontWeight, Hsla, MouseButton, Role, SharedString, Stateful, Window,
};
use yunta_domain::event::DecisionKind;
use yunta_protocol::thread::{AddresseeKind, ThreadEntryBody};
use yunta_render::run_window::{
    Action, Button, KeptNote, LineTone, NoteStanding, Press, TonedLine, Writing, WritingBox,
    UNCHECKED_INPUTS,
};

use super::choose::Value;
use super::fields::Field;
use super::paint::ink_of;
use super::piece::Does;
use super::text::with_code;
use super::{RunWindowView, NARROW_TALK};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::Icon;
use crate::views::picker::focus_ring;
use crate::views::text_input::TextInput;
use crate::views::writing_box::{inner_corner, writing_box, COLUMN_WIDTH, SEND_KEYS};
use crate::workspaces_model::format_operation_inputs_for_display;

/// The most of the window that what stands over the text takes. Past it, it scrolls: the text and
/// the buttons stay in sight.
const ABOVE_SHARE: f32 = 0.34;

/// How strong the color behind what is asked is: it says how it stands and leaves the words read.
const ASKED_SHADE: f32 = 0.55;

/// The most rows of the inputs of an operation in sight, in pixels.
const INPUTS_HEIGHT: f32 = 176.;

/// The sign of what is asked, and how it stands.
#[derive(Clone, Copy)]
enum Asked {
    Nothing,
    Decides,
    Questions,
    Failed,
}

fn toned(tone: LineTone, text: impl Into<String>) -> TonedLine {
    TonedLine {
        tone,
        text: text.into(),
    }
}

/// Leaves the focus where it was when a person presses `control` with the mouse.
pub(super) fn keeps_the_focus(control: Stateful<Div>) -> Stateful<Div> {
    control.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
}

/// Lines in the color of what they say, read one by one.
pub(super) fn lines(
    id: &str,
    lines: &[TonedLine],
    letter: f32,
    t: &DesktopTheme,
) -> Vec<AnyElement> {
    let lines = lines.iter().enumerate().map(|(at, line)| {
        let (words, painted) = with_code(&line.text, t);
        let ink = match line.tone {
            LineTone::Plain => t.ink_body(),
            tone => ink_of(tone, t),
        };
        div()
            .id(SharedString::from(format!("{id}-{at}")))
            .role(Role::Label)
            .aria_label(words)
            .text_size(t.scaled(letter))
            .line_height(t.scaled(20.))
            .text_color(ink)
            .child(painted)
            .into_any_element()
    });
    lines.collect()
}

/// What a published operation was given, which nobody checked.
pub(super) fn unchecked(
    id: &'static str,
    inputs: &BTreeMap<String, String>,
    t: &DesktopTheme,
) -> Option<AnyElement> {
    let rows = format_operation_inputs_for_display(inputs);
    if rows.is_empty() {
        return None;
    }
    let escaped = rows.iter().any(|row| row.had_control_chars);
    let mut list = div()
        .id(SharedString::from(format!("{id}-rows")))
        .flex()
        .flex_col()
        .gap(t.scaled(6.))
        .max_h(t.scaled(INPUTS_HEIGHT))
        .overflow_y_scroll();
    for (at, row) in rows.iter().enumerate() {
        let value = match row.value.as_str() {
            "" => "(empty)",
            value => value,
        };
        let words = format!("{}: {value}", row.key);
        list = list.child(
            div()
                .id(SharedString::from(format!("{id}-{at}")))
                .role(Role::ListItem)
                .aria_label(words)
                .flex_shrink_0()
                .font_family(mono_font_family())
                .child(
                    div()
                        .text_color(t.ink_muted())
                        .child(SharedString::from(row.key.clone())),
                )
                .child(
                    div()
                        .text_color(t.ink_primary())
                        .child(SharedString::from(value.to_string())),
                ),
        );
    }
    let card = div()
        .id(id)
        .role(Role::List)
        .aria_label(UNCHECKED_INPUTS)
        .flex()
        .flex_col()
        .gap(t.scaled(6.))
        .my(t.scaled(6.))
        .p(t.scaled(10.))
        .rounded(t.scaled(6.))
        .border_1()
        .border_color(t.tone_warning_border())
        .bg(t.surface_raised())
        .text_size(t.scaled(12.))
        .line_height(t.scaled(17.))
        .child(
            div()
                .text_color(t.ink_primary())
                .font_weight(FontWeight::MEDIUM)
                .child(UNCHECKED_INPUTS),
        )
        .child(list)
        .children(escaped.then(|| {
            let says = "Control characters are shown as escape sequences.";
            div().text_color(t.tone_warning_fg()).child(says)
        }));
    Some(card.into_any_element())
}

/// A place somebody took, with the button that lets it go.
pub(super) fn chip(
    id: &'static str,
    words: &SharedString,
    drops: Stateful<Div>,
    t: &DesktopTheme,
) -> Div {
    let ink = t.tone_accent_fg();
    div()
        .flex()
        .items_center()
        .gap(t.scaled(4.))
        .max_w_full()
        .min_h(t.scaled(26.))
        .pl(t.scaled(9.))
        .pr(t.scaled(2.))
        .rounded(t.scaled(6.))
        .bg(t.tone_accent_bg())
        .font_family(mono_font_family())
        .text_size(t.scaled(12.))
        .line_height(t.scaled(17.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
        .child(
            div()
                .id(id)
                .role(Role::Label)
                .aria_label(words.clone())
                .min_w_0()
                .child(words.clone()),
        )
        .child(
            drops
                .size(t.scaled(26.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(t.scaled(5.))
                .hover(|button| button.bg(t.control_highlight()))
                .child(Icon::Close.draw(t, 13., ink)),
        )
}

/// How a button of the box looks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Weight {
    Main,
    Plain,
    Quiet,
}

/// The face of a button of the box, around `button`, which says what it does.
pub(super) fn faced(
    button: Stateful<Div>,
    weight: Weight,
    off: bool,
    grows: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let button = keeps_the_focus(button)
        .flex_shrink_0()
        .when(grows, |button| button.flex_grow(1.))
        .flex()
        .items_center()
        .justify_center()
        .gap(t.scaled(6.))
        .min_h(t.scaled(36.))
        .px(t.scaled(if weight == Weight::Quiet { 10. } else { 12. }))
        .rounded(t.scaled(8.))
        .border_1()
        .text_size(t.scaled(if weight == Weight::Quiet { 13. } else { 13.5 }))
        .font_weight(if weight == Weight::Quiet {
            FontWeight::MEDIUM
        } else {
            FontWeight::SEMIBOLD
        });
    let button = match weight {
        Weight::Main => button
            .border_color(gpui::transparent_black())
            .bg(t.control_primary_bg())
            .text_color(t.control_primary_ink()),
        Weight::Plain => button
            .border_color(t.border_default())
            .bg(t.surface_raised())
            .text_color(t.ink_primary()),
        Weight::Quiet => button
            .border_color(gpui::transparent_black())
            .text_color(t.ink_body()),
    };
    if off {
        // It can be pressed all the same: the press says what is missing.
        return button.opacity(0.5).cursor_default();
    }
    button.hover(|button| {
        button.bg(match weight {
            Weight::Main => t.control_primary_highlight(),
            Weight::Plain | Weight::Quiet => t.control_highlight(),
        })
    })
}

/// The id of a button, which tells it from the others of its box.
fn id_of(press: &Press) -> SharedString {
    match press {
        Press::Send => "run-send".into(),
        Press::Interrupt => "run-interrupt".into(),
        Press::Option(option) => format!("run-option-{option}").into(),
        Press::AskInSideChat => "run-ask-in-side-chat".into(),
        Press::StartOver => "run-start-over".into(),
        Press::Resume => "run-resume".into(),
        Press::Continue => "run-continue".into(),
        Press::StartFollowUp => "run-start-follow-up".into(),
        Press::SetUpFollowUp => "run-set-up-follow-up".into(),
    }
}

/// Whether the reason of a button that is off needs a line: that something has to be written
/// shows by itself.
fn says_why(button: &Button, writing: &Writing) -> bool {
    button.off.is_some()
        && (matches!(button.press, Press::Option(_))
            || matches!(writing.to, AddresseeKind::NextAgent { .. })
            || !writing.text.trim().is_empty()
            || writing.quote.is_some())
}

/// Why its buttons are off, each reason once and after the name of its button where another one
/// stands beside it. What holds the whole window is `told_above`, under its title.
fn reasons(writing: &Writing, buttons: &[&Button], told_above: bool) -> Vec<TonedLine> {
    if let Some(off) = &writing.off {
        return if told_above {
            Vec::new()
        } else {
            vec![off.clone()]
        };
    }
    let mut why: Vec<TonedLine> = Vec::new();
    for button in buttons.iter().filter(|button| says_why(button, writing)) {
        let off = button.off.as_deref().unwrap_or_default();
        let words = if buttons.len() > 1 {
            format!("{}: {off}", button.label)
        } else {
            off.to_string()
        };
        if !why.iter().any(|line| line.text == words) {
            why.push(toned(LineTone::Plain, words));
        }
    }
    why
}

impl RunWindowView {
    /// What stands at the bottom of the window. `gone` says how much of its way it went when the
    /// person comes from New run.
    pub(super) fn foot(
        &mut self,
        writing: &WritingBox,
        gone: Option<f32>,
        t: &DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let height = f32::from(window.viewport_size().height) / t.zoom;
        let content = match writing {
            WritingBox::ReadOnly(says) => {
                return self.around_the_box(read_only(says, t), t);
            }
            WritingBox::Reading => self.parts(None, height, t, cx),
            WritingBox::Writing(writing) => self.parts(Some(writing), height, t, cx),
            WritingBox::Confirming(confirms) => self.confirming(confirms, height, t, cx),
        };
        let writes = self.is_in_the_box(window, cx);
        // In a short window it gives way in what scrolls, and its buttons stay in sight.
        let framed = writing_box("run-box", "Write to the run", writes, t)
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(content);
        let framed = self.kept_parts(cx).writing_box.bring(framed, gone);
        self.around_the_box(framed, t)
    }

    fn around_the_box(&self, content: impl IntoElement, t: &DesktopTheme) -> Div {
        let narrow = self.shares.talk < NARROW_TALK;
        let (sides, below) = if narrow { (10., 10.) } else { (20., 14.) };
        div()
            .flex_shrink_1()
            .min_h_0()
            .w_full()
            .flex()
            .justify_center()
            .px(t.scaled(sides))
            .pt(t.scaled(6.))
            .pb(t.scaled(below))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .max_w(t.scaled(COLUMN_WIDTH))
                    .flex()
                    .flex_col()
                    .child(content),
            )
    }

    /// The box while a person writes. With no `writing` the thread is on its way and nothing can
    /// be sent.
    fn parts(
        &mut self,
        writing: Option<&Writing>,
        height: f32,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let above = writing.map(|writing| self.above(writing, height, t, cx));
        let text = self.input(&Field::Text).map(|input| {
            div()
                .debug_selector(|| "run-text".to_string())
                .flex_shrink_0()
                .px(t.scaled(15.))
                .pt(t.scaled(12.))
                .pb(t.scaled(2.))
                .child(input)
        });
        let bar = writing.map(|writing| self.bar(writing, t, cx));
        let written = Rc::clone(&self.box_height);
        // The confirmation that takes its place is as tall, so the thread over it does not move.
        let measure = canvas(
            move |bounds, _, _| written.set(bounds.size.height),
            |_, (), _, _| {},
        );
        let bar = bar.unwrap_or_else(|| div().min_h(t.scaled(52.)).into_any_element());
        div()
            .relative()
            .w_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(measure.absolute().size_full())
            .children(above)
            .children(text)
            .child(div().flex_shrink_0().child(bar))
            .into_any_element()
    }

    /// What a person reads before they write: what is asked, and what already goes with an answer.
    fn above(
        &mut self,
        writing: &Writing,
        height: f32,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let line = t.border_subtle();
        let done = (!writing.done.is_empty()).then(|| {
            div()
                .id("run-done")
                .role(Role::Status)
                .px(t.scaled(14.))
                .py(t.scaled(9.))
                .border_b_1()
                .border_color(line)
                .children(lines("run-done", &writing.done, 13., t))
        });
        let asked = self.asked(writing, t, cx);
        let amount = writing.amount.as_ref().and_then(|amount| {
            let input = self.input(&Field::Amount)?;
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(t.scaled(10.))
                    .px(t.scaled(14.))
                    .pt(t.scaled(10.))
                    .text_size(t.scaled(13.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w(relative(0.5))
                            .text_color(t.ink_muted())
                            .child(amount.label),
                    )
                    .child(
                        div()
                            .debug_selector(|| "run-amount".to_string())
                            .flex_1()
                            .min_w_0()
                            .child(input),
                    ),
            )
        });
        let notes: Vec<Div> = (writing.notes.iter().enumerate())
            .map(|(at, note)| self.note(at, note, t, cx))
            .collect();
        let quote = writing.quote.as_ref().map(|quote| {
            let words = SharedString::from(quote.clone());
            let drops = Does::Act(Action::DropQuote);
            let id = "run-drop-quote".into();
            let drops = self.control(&id, Role::Button, "Remove quote", &drops, t, cx);
            let keeps = writing.keeps_note.then(|| {
                let keeps = Does::Act(Action::KeepNote);
                let id = "run-keep-note".into();
                keeps_the_focus(self.small_button(&id, &"Keep note".into(), &keeps, t, cx))
            });
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(t.scaled(6.))
                .pt(t.scaled(10.))
                .px(t.scaled(12.))
                .child(chip("run-quote", &words, keeps_the_focus(drops), t))
                .children(keeps)
        });
        div()
            .id("run-above")
            .min_h_0()
            .max_h(t.scaled(height * ABOVE_SHARE))
            .overflow_y_scroll()
            .children(done)
            .children(asked)
            .children(amount)
            .children(notes)
            .children(quote)
            .into_any_element()
    }

    fn asked(&mut self, writing: &Writing, t: &DesktopTheme, cx: &Context<Self>) -> Option<Div> {
        let (heading, painted) = with_code(writing.heading.as_deref()?, t);
        let (icon, ink, shade) = match self.how_it_asks(writing, cx) {
            Asked::Nothing => (Icon::Alert, t.ink_muted(), t.surface_subtle()),
            Asked::Decides => (Icon::Waiting, t.tone_warning_fg(), t.tone_warning_bg()),
            Asked::Questions => (Icon::Help, t.tone_warning_fg(), t.tone_warning_bg()),
            Asked::Failed => (Icon::Alert, t.tone_danger_fg(), t.tone_danger_bg()),
        };
        let which = writing.which.as_ref().map(|(words, next)| {
            let goes = Does::Act(Action::GoTo(next.clone()));
            let id = "run-which-decision".into();
            let words = SharedString::from(words.clone());
            keeps_the_focus(self.link(&id, &words, &goes, 13., t, cx)).flex_shrink_0()
        });
        let said = div()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .id("run-asks")
                    .role(Role::Heading)
                    .aria_level(2)
                    .aria_label(heading)
                    .debug_selector(|| "run-asks".to_string())
                    .text_size(t.scaled(14.))
                    .line_height(t.scaled(21.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(painted),
            )
            .children(lines("run-asks-more", &writing.details, 13., t))
            .children(unchecked("run-asks-inputs", &writing.unchecked_inputs, t));
        Some(
            div()
                .flex()
                .items_start()
                .gap(t.scaled(10.))
                .px(t.scaled(14.))
                .pt(t.scaled(11.))
                .pb(t.scaled(10.))
                .border_b_1()
                .border_color(t.border_subtle())
                .bg(faded(shade))
                .when(writing.done.is_empty(), |band| {
                    band.rounded_t(inner_corner(t))
                })
                .child(div().mt(t.scaled(3.)).child(icon.draw(t, 16., ink)))
                .child(said)
                .children(which),
        )
    }

    pub(super) fn asks_questions(&self, writing: &Writing, cx: &Context<Self>) -> bool {
        matches!(self.how_it_asks(writing, cx), Asked::Questions)
    }

    fn how_it_asks(&self, writing: &Writing, cx: &Context<Self>) -> Asked {
        let AddresseeKind::Decision { decision } = &writing.to else {
            return Asked::Nothing;
        };
        let kind = self.entries(cx).iter().find_map(|entry| match &entry.body {
            ThreadEntryBody::Decision {
                decision: of,
                decision_kind,
                ..
            } if of == decision => Some(*decision_kind),
            _ => None,
        });
        match kind {
            Some(DecisionKind::Failure) => Asked::Failed,
            Some(DecisionKind::Questions) => Asked::Questions,
            _ => Asked::Decides,
        }
    }

    fn note(&mut self, at: usize, note: &KeptNote, t: &DesktopTheme, cx: &Context<Self>) -> Div {
        let opens = !matches!(
            note.standing,
            NoteStanding::Kept { by: Some(_) } | NoteStanding::Keeping
        );
        let says = note.says();
        let says = match (&note.standing, says.is_empty()) {
            (_, true) => Vec::new(),
            (NoteStanding::NotKept { .. }, _) => vec![toned(LineTone::Bad, says)],
            _ => vec![toned(LineTone::Plain, says)],
        };
        let (part, passage) = (&note.part, note.passage);
        let mut acts = Vec::new();
        if opens {
            let does = Does::Act(Action::OpenNote(part.clone(), passage));
            acts.push(("Open", does));
        }
        if note.removable() {
            let does = Does::Act(Action::RemoveNote(part.clone(), passage));
            acts.push(("Remove", does));
        }
        let mut links = Vec::new();
        for (word, does) in acts {
            let id = format!("run-note-{at}-{}", word.to_lowercase()).into();
            let link = self.link(&id, &word.into(), &does, 13., t, cx);
            let link = link.aria_label(format!("{word} the note on {}", note.place));
            links.push(keeps_the_focus(link).flex_shrink_0().px(t.scaled(6.)));
        }
        div()
            .flex()
            .items_start()
            .gap(t.scaled(8.))
            .pl(t.scaled(14.))
            .pr(t.scaled(10.))
            .py(t.scaled(8.))
            .border_b_1()
            .border_color(t.border_subtle())
            .text_size(t.scaled(13.))
            .line_height(t.scaled(20.))
            .child(
                div()
                    .id(SharedString::from(format!("run-note-{at}")))
                    .role(Role::Note)
                    .aria_label(format!("Note on {}: {}", note.place, note.words))
                    .flex_1()
                    .min_w_0()
                    .child(place(&note.place, t))
                    .child(
                        div()
                            .text_color(t.ink_primary())
                            .child(SharedString::from(note.words.clone())),
                    )
                    .children(lines(&format!("run-note-{at}-says"), &says, 13., t)),
            )
            .children(links)
    }

    /// Whom it goes to and what can be done with it.
    fn bar(&mut self, writing: &Writing, t: &DesktopTheme, cx: &mut Context<Self>) -> AnyElement {
        let narrow = self.shares.talk < NARROW_TALK;
        let (aside, mut others): (Vec<&Button>, Vec<&Button>) =
            (writing.buttons.iter()).partition(|button| button.press == Press::AskInSideChat);
        let why = reasons(writing, &others, self.shows_its_title());
        // The daemon names first the option that goes forward, and it stands last, where Send
        // does.
        if matches!(writing.to, AddresseeKind::Decision { .. }) {
            others.reverse();
        }
        let why = (!why.is_empty()).then(|| {
            div()
                .px(t.scaled(15.))
                .pt(t.scaled(2.))
                .children(lines("run-why", &why, 13., t))
        });
        let recipients = self.recipients(writing, t, cx);
        let from = writing.note.as_ref().map(|note| {
            div()
                .id("run-from")
                .role(Role::Label)
                .aria_label(note.clone())
                .flex()
                .items_center()
                .gap(t.scaled(6.))
                .pl(t.scaled(5.))
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(Icon::Branch.draw(t, 14., t.ink_muted()))
                .child(SharedString::from(note.clone()))
        });
        let mut bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(t.scaled(6.))
            .min_h(t.scaled(52.))
            .px(t.scaled(10.))
            .pt(t.scaled(6.))
            .pb(t.scaled(10.))
            .children(recipients.map(|to| div().when(narrow, |to| to.w_full()).child(to)))
            .children(from);
        for button in aside {
            bar = bar.child(self.box_button(button, writing, t, cx));
        }
        if !narrow && !writing.recipients.is_empty() {
            bar = bar.child(div().flex_1());
        }
        for button in others {
            let pressed = self.box_button(button, writing, t, cx);
            bar = bar.child(match &button.model {
                None => pressed.into_any_element(),
                Some(pill) => {
                    let off = writing.off.as_ref().map(|line| line.text.as_str());
                    let pair = self.with_its_model(pill, pressed, off, narrow, t, cx);
                    pair.into_any_element()
                }
            });
        }
        div().children(why).child(bar).into_any_element()
    }

    fn recipients(
        &mut self,
        writing: &Writing,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if let [alone] = writing.recipients.as_slice() {
            // What the box says over the text already tells whom an answer or another run is for.
            let is_an_agent = matches!(
                writing.to,
                AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. }
            );
            let label = SharedString::from(alone.label.clone());
            let said = div()
                .id("run-to")
                .role(Role::Label)
                .aria_label(label.clone())
                .pl(t.scaled(5.))
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(label);
            return is_an_agent.then(|| said.into_any_element());
        }
        if writing.recipients.is_empty() {
            return None;
        }
        let values = writing.recipients.iter().map(|recipient| Value {
            label: recipient.label.clone().into(),
            picked: recipient.chosen,
            does: Does::Act(Action::WriteTo(recipient.to.clone())),
        });
        let values = values.collect();
        Some(self.select("run-recipient", "Recipient", values, t, cx))
    }

    fn box_button(
        &mut self,
        button: &Button,
        writing: &Writing,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let narrow = self.shares.talk < NARROW_TALK;
        let quiet = matches!(button.press, Press::AskInSideChat | Press::Interrupt);
        let weight = match (button.main, quiet) {
            (true, _) => Weight::Main,
            (false, true) => Weight::Quiet,
            (false, false) => Weight::Plain,
        };
        let off = writing.off.as_ref().map(|line| line.text.clone());
        let off = off.or_else(|| button.off.clone());
        let ink = match weight {
            Weight::Main => t.control_primary_ink(),
            Weight::Plain | Weight::Quiet => t.ink_muted(),
        };
        let mut label = button.label.clone();
        if let Some(to) = &button.to {
            label = format!("{label}, goes to {to}");
        }
        if button.recommended {
            label.push_str(", recommended");
        }
        let id = id_of(&button.press);
        let handle = self.handle(&id, cx);
        let selector = id.to_string();
        let press = button.press.clone();
        // What it lacks is words, so that is where the person goes.
        let asks_for_words = button.off.is_some() && !matches!(press, Press::Option(_));
        let pressed = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .debug_selector(move || selector.clone())
            .track_focus(&handle)
            .cursor_pointer()
            .focus_visible(|button| button.shadow(focus_ring(t)))
            .when_some(off.clone(), |button, off| button.aria_description(off))
            .when(button.main, |button| button.aria_keyshortcuts(SEND_KEYS))
            .on_click(cx.listener(move |view, _, window, cx| {
                view.act(Action::Press(press.clone()), cx);
                if asks_for_words {
                    view.text_focus(&Field::Text, cx).focus(window, cx);
                }
            }));
        faced(pressed, weight, off.is_some(), narrow, t)
            .children((button.press == Press::AskInSideChat).then(|| Icon::Note.draw(t, 15., ink)))
            .child(SharedString::from(button.label.clone()))
            .children(button.to.as_ref().map(|to| {
                div()
                    .text_size(t.scaled(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink)
                    .opacity(0.85)
                    .child(SharedString::from(format!("→ {to}")))
            }))
            .children((button.recommended).then(|| Icon::Recommended.draw(t, 13., ink)))
    }

    /// Whether the person is in the text, the confirmation or one of their buttons.
    pub(super) fn is_in_the_box(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.is_confirming(window, cx)
            || [Field::Text, Field::Amount]
                .iter()
                .filter_map(|field| self.input(field))
                .any(|input| is_in(&input, window, cx))
    }

    fn is_confirming(&self, window: &Window, cx: &Context<Self>) -> bool {
        let of = self.handles.get(super::confirming::CONFIRMATION);
        of.is_some_and(|confirmation| confirmation.contains_focused(window, cx))
    }
}

fn is_in(input: &Entity<TextInput>, window: &Window, cx: &App) -> bool {
    input.focus_handle(cx).is_focused(window)
}

fn faded(shade: Hsla) -> Hsla {
    shade.opacity(ASKED_SHADE)
}

/// The place a note is on.
pub(super) fn place(words: &str, t: &DesktopTheme) -> Div {
    div()
        .font_family(mono_font_family())
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .text_color(t.tone_accent_fg())
        .child(SharedString::from(words.to_string()))
}

/// The line in place of the box for a reader who cannot write.
fn read_only(says: &'static str, t: &DesktopTheme) -> AnyElement {
    div()
        .id("run-read-only")
        .role(Role::Status)
        .aria_label(says)
        .debug_selector(|| "run-read-only".to_string())
        .px(t.scaled(14.))
        .py(t.scaled(12.))
        .border_1()
        .border_color(t.border_subtle())
        .rounded(t.scaled(12.))
        .bg(t.surface_subtle())
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .child(says)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(label: &str, press: Press, off: Option<&str>) -> Button {
        Button {
            press,
            label: label.to_string(),
            to: None,
            main: false,
            recommended: false,
            off: off.map(str::to_string),
            model: None,
        }
    }

    fn writing(text: &str) -> Writing {
        Writing {
            to: AddresseeKind::NextRun { includes: None },
            done: Vec::new(),
            heading: None,
            details: Vec::new(),
            unchecked_inputs: BTreeMap::new(),
            which: None,
            amount: None,
            notes: Vec::new(),
            quote: None,
            keeps_note: false,
            text: text.to_string(),
            placeholder: String::new(),
            recipients: Vec::new(),
            note: None,
            buttons: Vec::new(),
            off: None,
            quotes_as: "Quote in request",
        }
    }

    fn said(writing: &Writing, buttons: &[Button]) -> Vec<String> {
        let buttons: Vec<&Button> = buttons.iter().collect();
        let said = reasons(writing, &buttons, false)
            .into_iter()
            .map(|line| line.text);
        said.collect()
    }

    #[test]
    fn a_reason_is_said_once_and_only_when_it_does_not_show_by_itself() {
        let resume = button("Resume", Press::Resume, Some("Write something first."));
        let one = [resume.clone()];
        assert!(said(&writing(""), &one).is_empty());
        assert_eq!(said(&writing("more"), &one), ["Write something first."]);
        let over = button("Start over", Press::StartOver, Some("Not now."));
        assert_eq!(
            said(&writing("more"), &[resume.clone(), over, resume]),
            ["Resume: Write something first.", "Start over: Not now."]
        );
    }

    #[test]
    fn a_connection_that_is_down_is_the_only_reason() {
        let mut writing = writing("more");
        writing.off = Some(toned(LineTone::Bad, "Offline"));
        let off = [button("Send", Press::Send, Some("Offline"))];
        assert_eq!(said(&writing, &off), ["Offline"]);
        assert!(reasons(&writing, &[&off[0]], true).is_empty());
    }
}
