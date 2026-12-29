//! The box at the bottom of the window, where a person writes to the run, answers it and signs.
//! It is one box at every moment: only what stands around its text changes.
//!
//! A press on a button of the box leaves the focus in its text, so a person can go on writing.

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::{
    canvas, div, prelude::*, px, AnyElement, App, Context, Div, Entity, Focusable, FontWeight,
    Hsla, MouseButton, Pixels, Role, SharedString, Stateful, Window,
};
use surco_tokens::Tone;
use yunta_domain::mark::Marked;
use yunta_render::mark::tone_of;
use yunta_render::run_window::{
    Action, Asks, Audience, Button, KeptNote, LineTone, Press, TonedLine, Writing, WritingBox,
    UNCHECKED_INPUTS,
};

use super::amounts::{band, may_not_fit};
use super::choose::Value;
use super::fields::Field;
use super::leeway::open_ways;
use super::paint::ink_of;
use super::piece::{tone_of_telling, Does};
use super::text::with_code;
use super::{RunWindowView, NARROW_TALK};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::{tip, Icon};
use crate::views::picker::focus_ring;
use crate::views::signs::sign;
use crate::views::text_input::TextInput;
use crate::views::writing_box::{writing_box, COLUMN_WIDTH, SEND_KEYS};
use crate::workspaces_model::format_operation_inputs_for_display;

/// The most of the window that what stands over the text takes. Past it, it scrolls: the text and
/// the buttons stay in sight.
const ABOVE_SHARE: f32 = 0.34;

/// The same while the ways a run can go are open in it: a person opened them to read them all, and
/// the thread gives way.
const OPEN_SHARE: f32 = 0.6;

/// How strong the color behind what is asked is: it says how it stands and leaves the words read.
const ASKED_SHADE: f32 = 0.55;

/// The most rows of the inputs of an operation in sight, in pixels.
const INPUTS_HEIGHT: f32 = 176.;

pub(super) fn keeps_the_focus(control: Stateful<Div>) -> Stateful<Div> {
    control.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
}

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Weight {
    Main,
    Plain,
    Quiet,
}

/// The buttons move to the next line together when the recipient and usage take the first.
pub(super) fn box_actions(grows: bool, t: &DesktopTheme) -> Div {
    div()
        .min_w_0()
        .max_w_full()
        .flex()
        .flex_wrap()
        .justify_end()
        .items_center()
        .gap(t.scaled(8.))
        .when(grows, Styled::flex_grow_1)
}

/// The face of a button of the box, around `button`, which says what it does.
pub(super) fn faced(
    button: Stateful<Div>,
    weight: Weight,
    muted: bool,
    grows: bool,
    t: &DesktopTheme,
) -> Stateful<Div> {
    let button = keeps_the_focus(button)
        .min_w_0()
        .max_w_full()
        .when(grows, Styled::flex_grow_1)
        .flex()
        .items_center()
        .justify_center()
        .gap(t.scaled(8.))
        .min_h(t.scaled(40.))
        .px(t.scaled(if grows { 8. } else { 13. }))
        .py(t.scaled(6.))
        .rounded(t.scaled(11.))
        .border_1()
        .text_size(t.scaled(13.))
        .line_height(t.scaled(18.))
        .text_center()
        .font_weight(if weight == Weight::Quiet {
            FontWeight::MEDIUM
        } else {
            FontWeight::SEMIBOLD
        });
    if muted {
        return button
            .border_color(gpui::transparent_black())
            .bg(t.surface_subtle())
            .text_color(t.ink_muted())
            .cursor_default();
    }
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
    button.hover(|button| {
        button.bg(match weight {
            Weight::Main => t.control_primary_highlight(),
            Weight::Plain | Weight::Quiet => t.control_highlight(),
        })
    })
}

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

impl RunWindowView {
    fn box_corner(&self, t: &DesktopTheme) -> Pixels {
        t.scaled(if self.shares.talk < NARROW_TALK {
            17.
        } else {
            21.
        })
    }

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
        if open_ways(writing).is_none() {
            self.leeway.are_closed();
        }
        let content = match writing {
            WritingBox::ReadOnly(says) => {
                let row = read_only(says, self.run_meter(None, t, cx), t);
                return self.around_the_box(row, t);
            }
            WritingBox::Reading => self.parts(None, height, t, window, cx),
            WritingBox::Writing(writing) => self.parts(Some(writing), height, t, window, cx),
            WritingBox::Confirming(confirms) => self.confirming(confirms, height, t, cx),
        };
        let writes = self.is_in_the_box(window, cx);
        // In a short window it gives way in what scrolls, and its buttons stay in sight.
        let framed = writing_box("run-box", "Write to the run", writes, t)
            .rounded(self.box_corner(t))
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
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let above = writing.map(|writing| self.above(writing, height, t, window, cx));
        let text = self.input(&Field::Text).map(|input| {
            let (side, top) = match writing {
                Some(writing) if writing.heading.is_some() => {
                    if self.shares.talk < NARROW_TALK {
                        (12., 10.)
                    } else {
                        (17., 13.)
                    }
                }
                _ => (19., 16.),
            };
            div()
                .debug_selector(|| "run-text".to_string())
                .flex_shrink_0()
                .px(t.scaled(side))
                .pt(t.scaled(top))
                .pb(t.scaled(2.))
                .child(input)
        });
        let bar = match writing {
            Some(writing) => self.bar(writing, t, cx),
            None => self.box_bar(true, t).children(self.run_meter(None, t, cx)),
        };
        let written = Rc::clone(&self.box_height);
        // The confirmation that takes its place is as tall, so the thread over it does not move.
        let measure = canvas(
            move |bounds, _, _| written.set(bounds.size.height),
            |_, (), _, _| {},
        );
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
        window: &Window,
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
        let ways = writing.leeway.as_ref();
        let ways = ways.and_then(|leeway| leeway.options.as_ref());
        let share = if ways.is_some() {
            OPEN_SHARE
        } else {
            ABOVE_SHARE
        };
        let ways = ways.map(|ways| self.ways(ways, t, window, cx));
        let fits = writing.may_not_fit.as_ref();
        let fits = fits.map(|fit| band(t).child(may_not_fit(fit, t)));
        let amount = writing.amount.as_ref();
        let amount = amount.map(|amount| band(t).child(self.amount_to_add(amount, t, cx)));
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
            .debug_selector(|| "run-above".to_string())
            .min_h_0()
            .max_h(t.scaled(height * share))
            .overflow_y_scroll()
            .track_scroll(&self.leeway.above)
            .children(done)
            .children(asked)
            .children(ways)
            .children(fits)
            .children(amount)
            .children(notes)
            .children(quote)
            .into_any_element()
    }

    /// What is said under a question. The words that warn of files open the change of the first.
    fn asked_lines(
        &mut self,
        details: &[TonedLine],
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let mut said = lines("run-asks-more", details, 13., t);
        for (at, (line, painted)) in details.iter().zip(&mut said).enumerate() {
            if let Some(path) = &line.opens {
                let id = format!("run-asks-more-{at}").into();
                let link = self.warning(&id, &line.text, path, t, cx);
                *painted = keeps_the_focus(link).into_any_element();
            }
        }
        said
    }

    fn asked(&mut self, writing: &Writing, t: &DesktopTheme, cx: &Context<Self>) -> Option<Div> {
        let (heading, painted) = with_code(writing.heading.as_deref()?, t);
        let narrow = self.shares.talk < NARROW_TALK;
        let mark = writing.asks.mark();
        let shade = match tone_of(mark) {
            Tone::Danger => t.tone_danger_bg(),
            Tone::Warning => t.tone_warning_bg(),
            _ => t.surface_subtle(),
        };
        // by hand: the names a test finds the sign by
        let selector = match writing.asks {
            Asks::Nothing => "run-asks-nothing",
            Asks::Decision => "run-asks-decision",
            Asks::Questions => "run-asks-questions",
            Asks::Failure => "run-asks-failure",
        };
        let which = writing.which.as_ref().map(|(words, next)| {
            let goes = Does::Act(Action::GoTo(next.clone()));
            let id = "run-which-decision".into();
            let words = SharedString::from(words.clone());
            keeps_the_focus(self.link(&id, &words, &goes, 13., t, cx)).flex_shrink_0()
        });
        let leeway = writing.leeway.as_ref();
        let leeway = leeway.map(|leeway| self.leeway_line(leeway, t, cx));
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
                    .text_size(t.scaled(if narrow { 14. } else { 15. }))
                    .line_height(t.scaled(21.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(painted),
            )
            .children(leeway)
            .children(self.asked_lines(&writing.details, t, cx))
            .children(unchecked("run-asks-inputs", &writing.unchecked_inputs, t))
            .children(which.map(|link| div().flex().child(link)));
        Some(
            div()
                .flex()
                .items_start()
                .gap(t.scaled(if narrow { 6. } else { 8. }))
                .pl(t.scaled(if narrow { 12. } else { 17. }))
                .pr(t.scaled(if narrow { 9. } else { 12. }))
                .pt(t.scaled(if narrow { 11. } else { 13. }))
                .pb(t.scaled(if narrow { 9. } else { 11. }))
                .border_b_1()
                .border_color(t.border_subtle())
                .bg(faded(shade))
                .when(writing.done.is_empty(), |band| {
                    // GPUI clips to a rectangle. Keep the fill inside the frame's border.
                    band.rounded_t(self.box_corner(t) - px(1.))
                })
                .child(
                    div()
                        .debug_selector(|| selector.to_string())
                        .mt(t.scaled(2.))
                        .child(sign(mark, 17., t)),
                )
                .child(said),
        )
    }

    fn note(&mut self, at: usize, note: &KeptNote, t: &DesktopTheme, cx: &Context<Self>) -> Div {
        let says = Some(note.says()).filter(|says| !says.is_empty());
        let tone = tone_of_telling(note.standing.mark());
        let says: Vec<TonedLine> = says
            .map(|says| TonedLine::toned(tone, says))
            .into_iter()
            .collect();
        let acts = [
            ("Open", Action::OpenNote(note.clone())),
            ("Remove", Action::RemoveNote(note.clone())),
        ];
        let mut links = Vec::new();
        for (word, act) in acts.into_iter().filter(|_| note.editable()) {
            let id = format!("run-note-{at}-{}", word.to_lowercase()).into();
            let link = self.link(&id, &word.into(), &Does::Act(act), 13., t, cx);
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

    /// Messages end in a round send button. Answers and signatures need room for their words.
    pub(super) fn box_bar(&self, delivery: bool, t: &DesktopTheme) -> Div {
        let narrow = self.shares.talk < NARROW_TALK;
        let bar = div()
            .debug_selector(|| "run-bar".to_string())
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .min_h(t.scaled(52.));
        if delivery {
            return bar
                .gap(t.scaled(if narrow { 3. } else { 7. }))
                .px(t.scaled(if narrow { 6. } else { 9. }))
                .pb(t.scaled(7.));
        }
        bar.gap(t.scaled(8.))
            .pl(t.scaled(if narrow { 12. } else { 17. }))
            .pr(t.scaled(if narrow { 10. } else { 14. }))
            .pt(t.scaled(if narrow { 6. } else { 10. }))
            .pb(t.scaled(if narrow { 10. } else { 13. }))
    }

    /// Whom it goes to and what can be done with it.
    fn bar(&mut self, writing: &Writing, t: &DesktopTheme, cx: &mut Context<Self>) -> Div {
        let narrow = self.shares.talk < NARROW_TALK;
        let audience = writing.audience();
        let delivery = audience.is_some();
        let off = writing.why_off.iter();
        let off = off.map(|why| TonedLine::toned(LineTone::Plain, why.clone()));
        let mut why: Vec<TonedLine> = off.collect();
        // The title says only how the connection stands, and here it says what becomes of the words.
        why.extend(writing.off.clone());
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
                .flex_grow_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(t.scaled(6.))
                .pl(t.scaled(5.))
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(Icon::Branch.draw(t, 14., t.ink_muted()))
                .child(SharedString::from(note.clone()))
        });
        let mut actions = box_actions(narrow && !delivery, t);
        for button in writing
            .buttons
            .iter()
            .filter(|button| !delivery || button.main)
        {
            let pressed = self.box_button(button, writing, t, cx);
            actions = actions.child(match &button.model {
                None => pressed.into_any_element(),
                Some(pill) => {
                    let off = writing.off.as_ref().map(|line| line.text.as_str());
                    self.with_its_model(pill, pressed.flex_shrink_0(), off, narrow, t, cx)
                        .into_any_element()
                }
            });
        }
        let bar = self
            .box_bar(delivery, t)
            .children(recipients.map(|to| {
                div()
                    .min_w_0()
                    .flex_grow_1()
                    .flex_basis(t.scaled(120.))
                    .flex()
                    .child(to)
            }))
            .children(from)
            .children(self.run_meter(audience, t, cx))
            .children((!writing.buttons.is_empty()).then_some(actions));
        div().children(why).child(bar)
    }

    fn recipients(
        &mut self,
        writing: &Writing,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let chosen = writing
            .recipients
            .iter()
            .find(|recipient| recipient.chosen)?;
        let audience = writing.audience();
        let private = audience == Some(Audience::SideChat);
        let interrupt = writing
            .buttons
            .iter()
            .find(|button| !private && button.press == Press::Interrupt && button.off.is_none());
        let label = if private {
            "Side chat".into()
        } else {
            SharedString::from(chosen.label.clone())
        };
        let alone = writing.recipients.len() == 1 && !writing.may_ask && interrupt.is_none();
        let id = if alone { "run-to" } else { "run-recipient" };
        let theme = *t;
        let words = if private {
            "Side chat. Only you can see this question.".into()
        } else if interrupt.is_some() {
            "Change recipient or interrupt turn".into()
        } else {
            label.clone()
        };
        let to = div()
            .id(id)
            .debug_selector(move || id.to_string())
            .min_w_0()
            .max_w_full()
            .min_h(t.scaled(40.))
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .pl(t.scaled(5.))
            .pr(t.scaled(8.))
            .text_size(t.scaled(13.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.ink_primary())
            .tooltip(move |_, cx| tip(words.clone(), theme, cx))
            .children(audience.map(|audience| match audience {
                Audience::SideChat => Icon::Lock.draw(t, 19., t.tone_accent_fg()),
                Audience::Agent => Icon::Agent.draw(t, 22., t.tone_accent_fg()),
            }))
            .child(div().min_w_0().truncate().child(label.clone()));
        if alone {
            let said = to.role(Role::Label).aria_label(label);
            return Some(said.into_any_element());
        }
        let open = self.is_list_open(id);
        let handle = self.handle(&id.into(), cx);
        let to = to
            .role(Role::Button)
            .aria_label(format!("Recipient: {label}"))
            .aria_value(label)
            .when(private, |to| {
                to.aria_description("Only you can see this question.")
            })
            .aria_expanded(open)
            .rounded(t.scaled(10.))
            .cursor_pointer()
            .when(open, |to| to.bg(t.control_active()))
            .hover(|to| to.bg(t.control_highlight()))
            .focus_visible(|to| to.shadow(focus_ring(t)))
            .child(Icon::Down.draw(t, 14., t.ink_muted()));
        let mut values: Vec<_> = writing
            .recipients
            .iter()
            .map(|recipient| {
                let select = if audience.is_some() && recipient.chosen {
                    Action::AddressMessage(Audience::Agent)
                } else {
                    Action::WriteTo(recipient.to.clone())
                };
                Value {
                    label: recipient.label.clone().into(),
                    picked: recipient.chosen && !private,
                    does: Does::Act(select),
                }
            })
            .collect();
        if writing.may_ask {
            values.push(Value {
                label: "Side chat".into(),
                picked: private,
                does: Does::Act(Action::AddressMessage(Audience::SideChat)),
            });
        }
        if let Some(interrupt) = interrupt {
            values.push(Value {
                label: interrupt.label.clone().into(),
                picked: false,
                does: Does::Act(Action::Press(Press::Interrupt)),
            });
        }
        Some(self.opens(to, &handle, id, "Recipient".into(), Role::Menu, values, cx))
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
        let ink = if weight == Weight::Main && off.is_none() {
            t.control_primary_ink()
        } else {
            t.ink_muted()
        };
        let mut label = button.label.clone();
        if button.press == Press::Send {
            if let Some(to) = writing.recipients.iter().find(|to| to.chosen) {
                label = format!("Send to {}", to.label.trim_start_matches("To "));
            }
        }
        let destination = button.to.as_ref().map(|to| {
            let (arrow, words) = if to.is_return() {
                ("↩", ", returns to ")
            } else {
                ("→", ", goes to ")
            };
            label.push_str(words);
            label.push_str(to.node());
            SharedString::from(format!("{arrow} {}", to.node()))
        });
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
            .aria_label(label.clone())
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
        let send = writing.audience().is_some() && button.main;
        let aside = button.press == Press::AskInSideChat;
        let icon_only = send || (aside && !button.main);
        if icon_only {
            let theme = *t;
            let hint = SharedString::from(off.as_ref().unwrap_or(&label).clone());
            let icon = if send { Icon::Up } else { Icon::Lock };
            let size = if send { 38. } else { 40. };
            return faced(pressed, weight, off.is_some(), false, t)
                .flex_shrink_0()
                .min_h(t.scaled(size))
                .size(t.scaled(size))
                .p_0()
                .when(send, Styled::rounded_full)
                .tooltip(move |_, cx| tip(hint.clone(), theme, cx))
                .child(icon.draw(t, 22., ink));
        }
        let words = div()
            .flex()
            .items_center()
            .gap(t.scaled(5.))
            .min_w_0()
            .children(aside.then(|| Icon::Ask.draw(t, 17., ink)))
            .child(SharedString::from(button.label.clone()))
            .children(
                button
                    .recommended
                    .then(|| Icon::Recommended.draw(t, 13., ink)),
            );
        faced(pressed, weight, off.is_some(), narrow && !quiet, t)
            .when(narrow && destination.is_some(), |button| {
                button.flex_col().gap(t.scaled(1.)).min_h(t.scaled(46.))
            })
            .child(words)
            .children(destination.map(|to| {
                div()
                    .text_size(t.scaled(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink)
                    .child(to)
            }))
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

pub(super) fn place(words: &str, t: &DesktopTheme) -> Div {
    div()
        .font_family(mono_font_family())
        .text_size(t.scaled(12.))
        .line_height(t.scaled(18.))
        .text_color(t.tone_accent_fg())
        .child(SharedString::from(words.to_string()))
}

/// The line in place of the box for a reader who cannot write.
fn read_only(says: &'static str, meter: Option<AnyElement>, t: &DesktopTheme) -> Div {
    div()
        .debug_selector(|| "run-read-only".to_string())
        .flex()
        .items_center()
        .gap(t.scaled(8.))
        .min_h(t.scaled(48.))
        .px(t.scaled(14.))
        .py(t.scaled(6.))
        .border_1()
        .border_color(t.border_subtle())
        .rounded(t.scaled(12.))
        .bg(t.surface_subtle())
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .child(
            div()
                .id("run-read-only")
                .role(Role::Status)
                .aria_label(says)
                .flex_1()
                .min_w_0()
                .child(says),
        )
        .children(meter)
}
