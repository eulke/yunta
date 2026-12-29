//! The keys of the window, and the way Tab goes through it.
//!
//! The keys of one letter do nothing while a person writes, and are no bindings: a binding shows
//! in the menus of the system, which would take the letter from the texts. [`Key`] names what
//! each one does, for the menus and the palette to offer it too.
//!
//! Tab cannot go by what is painted, since a row out of sight is not: inside a column it goes by
//! the controls its rows say they have, and brings the row of the next one, see
//! [`super::roll::Roll::beside`].

use gpui::{
    div, prelude::*, px, Context, Div, Focusable, KeyDownEvent, Keystroke, MouseButton, Pixels,
    Role, SharedString, Stateful, Window,
};
use yunta_domain::document::Passage;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_render::run_window::{Action, ChatAct, Press, WritingBox};

use super::confirming::CONFIRMATION;
use super::evidence::code::reaching;
use super::fields::Field;
use super::plan::{control, AtPlace};
use super::{record, Lies, RunWindowView, Side};
use crate::actions::{DismissOverlay, EditCopy, SendMessage};
use crate::run_window::plan::{card_part_of, plans};
use crate::run_window::{CardPart, Evidence, Pointed, RecordSection, RunScreen};

/// How far an arrow scrolls a column: two lines.
const LINE_STEP: f32 = 42.;

/// How much of a column one page goes: a line stays, so the person finds where they were.
const PAGE: f32 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// The record of the run, or back from it.
    Record,
    NextPlace,
    PreviousPlace,
    /// The next place of what is asked that nobody opened.
    NextUnopened,
    /// The box, or what it asks to confirm.
    TheBox,
    SideChat,
    Main,
    Interrupt,
    VerifyReceipt,
    OpenInEditor,
}

/// Something of the run that opens beside its thread, and whether the reader did.
struct OpenPlace {
    evidence: Evidence,
    opened: bool,
}

/// Whether both are one place: the same step is one whatever version of its plan it is of.
fn is_at(place: &Evidence, at: Option<&Evidence>) -> bool {
    match (place, at) {
        (Evidence::Step { step, .. }, Some(Evidence::Step { step: at, .. })) => step == at,
        (Evidence::Plan { page, .. }, Some(Evidence::Plan { page: at, .. })) => page == at,
        (place, Some(at)) => place == at,
        (_, None) => false,
    }
}

/// The place after `at`, or before it. The first one when `at` is none of them.
fn place_beside(places: &[OpenPlace], at: Option<&Evidence>, forward: bool) -> Option<Evidence> {
    let now = places.iter().position(|place| is_at(&place.evidence, at));
    let next = match now {
        None => 0,
        Some(now) if forward => now + 1,
        Some(now) => now.checked_sub(1)?,
    };
    places.get(next).map(|place| place.evidence.clone())
}

/// The next place after `at` nobody opened, going on from the first one after the last.
fn next_unopened(places: &[OpenPlace], at: Option<&Evidence>) -> Option<Evidence> {
    let now = places.iter().position(|place| is_at(&place.evidence, at));
    let (before, after) = places.split_at(now.map_or(0, |now| now + 1));
    let mut in_order = after.iter().chain(before);
    let next = in_order.find(|place| !place.opened)?;
    Some(next.evidence.clone())
}

fn letter(stroke: &Keystroke) -> Option<Key> {
    let held = stroke.modifiers;
    if held.platform || held.control || held.function {
        return None;
    }
    // Where a letter stands behind another key, what it writes is what counts.
    Some(match stroke.key_char.as_deref().unwrap_or(&stroke.key) {
        "[" => Key::Record,
        "j" => Key::NextPlace,
        "k" => Key::PreviousPlace,
        "n" => Key::NextUnopened,
        "c" => Key::TheBox,
        "a" => Key::SideChat,
        _ => return None,
    })
}

impl RunWindowView {
    pub(super) fn keyed(&self, confirms: bool, cx: &Context<Self>) -> Stateful<Div> {
        let context = if confirms {
            "RunWindow Confirming"
        } else {
            "RunWindow"
        };
        div()
            .id("run-window")
            .role(Role::Main)
            .aria_label("Run")
            .debug_selector(|| "run-window".to_string())
            .relative()
            .key_context(context)
            .track_focus(&self.focus)
            .on_action(cx.listener(|view, _: &SendMessage, window, cx| {
                // The menu has it too, and nobody signs from a menu.
                if view.signing.is_none() {
                    view.key(Key::Main, window, cx);
                }
            }))
            .on_action(cx.listener(|view, _: &DismissOverlay, window, cx| {
                if !view.goes_back(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|view, _: &EditCopy, _, cx| {
                if !view.copy_selection(cx) {
                    view.copy_the_lines(cx);
                }
            }))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if view.takes(event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            // Nothing moves under a hand that presses.
            .capture_any_mouse_down(cx.listener(|view, event: &gpui::MouseDownEvent, _, cx| {
                // What a person does with the words they selected needs them.
                let keeps = event.modifiers.shift || view.pointing.is_on_acts();
                if !keeps && view.selection.take().is_some() {
                    cx.notify();
                }
                view.presses(true, cx);
            }))
            .capture_any_mouse_up(cx.listener(|view, _, _, cx| view.lets_go(cx)))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| view.lets_go(cx)),
            )
    }

    fn presses(&self, pressed: bool, cx: &mut Context<Self>) {
        self.connection.update(cx, |connection, cx| {
            connection.press_run_window(pressed, cx);
        });
    }

    fn lets_go(&mut self, cx: &mut Context<Self>) {
        self.end_selection();
        self.presses(false, cx);
    }

    pub fn key(&mut self, key: Key, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_picking_a_model(cx) {
            // Whoever goes elsewhere settled on the model the picker shows.
            self.leave_the_models(window, cx);
        }
        let evidence = self.screen(cx).and_then(RunScreen::evidence).cloned();
        let evidence = evidence.as_ref();
        match key {
            Key::Record if matches!(evidence, Some(Evidence::Record(_))) => {
                self.close_evidence(window, cx);
            }
            Key::Record => {
                self.goes_to_evidence(Some(Evidence::Record(RecordSection::Events)), window, cx)
            }
            Key::NextPlace => {
                let next = place_beside(&self.places(cx), evidence, true);
                self.goes_to_evidence(next, window, cx);
            }
            Key::PreviousPlace => {
                let next = place_beside(&self.places(cx), evidence, false);
                self.goes_to_evidence(next, window, cx);
            }
            Key::NextUnopened => {
                let next = next_unopened(&self.places(cx), evidence);
                match self.unread_part(cx).filter(|_| next.is_none()) {
                    Some(part) => self.go_to_part(part, cx),
                    None => self.goes_to_evidence(next, window, cx),
                }
            }
            Key::TheBox => {
                self.uncover_the_box(cx);
                match self.signing {
                    Some(_) => self.handle(&CONFIRMATION.into(), cx).focus(window, cx),
                    None => self.text_focus(&Field::Text, cx).focus(window, cx),
                }
            }
            Key::SideChat => {
                let opens = Action::Chat(ChatAct::Open);
                let is_open = self
                    .screen(cx)
                    .is_some_and(|it| it.window.side_chat_is_open());
                if is_open {
                    self.text_focus(&Field::ChatText, cx).focus(window, cx);
                } else {
                    self.act(opens, cx);
                }
            }
            Key::Main => self.sends(window, cx),
            Key::Interrupt => {
                self.uncover_the_box(cx);
                self.act(Action::Press(Press::Interrupt), cx);
            }
            Key::VerifyReceipt => self.verify_receipt(cx),
            Key::OpenInEditor => {
                // Without a file on show, the whole tree.
                let path = match evidence {
                    Some(Evidence::File { path }) => Some(path.as_str()),
                    _ => None,
                };
                self.open_in_editor(path, cx);
            }
        }
        cx.notify();
    }

    fn goes_to_evidence(
        &mut self,
        next: Option<Evidence>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(evidence) = next {
            self.show(evidence, None, window, cx);
        }
    }

    /// What the reader can go through, in the order the thread shows it: what the decision in the
    /// box is about, or the last plan and the last change of a run that asks nothing.
    fn places(&self, cx: &Context<Self>) -> Vec<OpenPlace> {
        let Some(window) = self.screen(cx).map(|screen| &screen.window) else {
            return Vec::new();
        };
        let entries = self.entries(cx);
        let asked = window.decision_in_the_box().map(|decision| {
            let of = window.plan_of(decision);
            let places = window.places(decision).into_iter();
            let places = places.filter_map(|place| {
                let evidence = Evidence::of_place(decision, of, &place.id)?;
                Some(OpenPlace {
                    evidence,
                    opened: place.opened,
                })
            });
            places.collect::<Vec<_>>()
        });
        if let Some(asked) = asked.filter(|asked| !asked.is_empty()) {
            return asked;
        }
        let steps = plans(entries).next_back().map(|plan| {
            plan.card.steps().map(|line| Evidence::Step {
                document: plan.document.clone(),
                step: line.step.id.clone(),
            })
        });
        let files = entries.iter().rev().find_map(|entry| match &entry.body {
            ThreadEntryBody::Changes { files, .. } => {
                Some(files.iter().map(|file| Evidence::File {
                    path: file.path.clone(),
                }))
            }
            _ => None,
        });
        let steps = steps.into_iter().flatten();
        let all = steps.chain(files.into_iter().flatten());
        all.map(|evidence| OpenPlace {
            evidence,
            opened: true,
        })
        .collect()
    }

    /// The first part of the plan's card that the decision in the box waits for a person to read.
    fn unread_part(&self, cx: &Context<Self>) -> Option<CardPart> {
        let window = &self.screen(cx)?.window;
        let decision = window.decision_in_the_box()?;
        let places = window.places(decision).into_iter();
        let mut unread = places.filter(|place| !place.opened);
        let (entries, of) = (self.entries(cx), window.plan_of(decision));
        unread.find_map(|place| card_part_of(entries, of, &place.id))
    }

    /// Sends what the person is at: a question from the side chat, else what the box holds. Nobody
    /// answers the run from the side chat.
    fn sends(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_in_the_chat(window, cx) {
            self.act(Action::Chat(ChatAct::Ask), cx);
        } else {
            self.press_main(window, cx);
        }
    }

    fn press_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.store.read(cx).clock.now();
        let Some(writing) = self.screen(cx).map(|screen| screen.window.writing_box(now)) else {
            return;
        };
        match writing {
            WritingBox::Confirming(it) if it.reads_again => self.act(Action::ReadAgain, cx),
            WritingBox::Confirming(_) => self.sign(cx),
            WritingBox::Writing(writing) => {
                let main = writing.main();
                if let Some(main) = main {
                    self.act(Action::Press(main.press.clone()), cx);
                }
                let is_an_option = |main: &yunta_render::run_window::Button| {
                    matches!(main.press, Press::Option(_))
                };
                // What it lacks is words, so that is where the person goes.
                if main.is_none_or(|main| main.off.is_some() && !is_an_option(main)) {
                    self.text_focus(&Field::Text, cx).focus(window, cx);
                }
            }
            WritingBox::Reading | WritingBox::ReadOnly(_) => {}
        }
    }

    /// Closes the innermost thing: the one the person is in, else what covers the thread.
    fn goes_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let (evidence, chat) = self.screen(cx).map_or((false, false), |screen| {
            (
                screen.evidence().is_some(),
                screen.window.side_chat_is_open(),
            )
        });
        let confirms = self.signing.is_some();
        let signs = self.handles.get(CONFIRMATION);
        let in_the_confirmation = signs.is_some_and(|it| it.contains_focused(window, cx));
        if self.list.take().is_some() {
            cx.notify();
        } else if self.shows_the_usage(cx) {
            self.leave_the_usage(window, cx);
        } else if self.is_picking_a_model(cx) {
            self.leave_the_models(window, cx);
        } else if chat && self.is_in_the_chat(window, cx) {
            self.close_chat(cx);
        } else if confirms && in_the_confirmation {
            self.act(Action::Back, cx);
        } else if !self.is_in_the_evidence(window, cx) && self.leaves_the_ways(window, cx) {
            cx.notify();
        } else if evidence {
            self.close_evidence(window, cx);
        } else if confirms {
            self.act(Action::Back, cx);
        } else if chat {
            self.close_chat(cx);
        } else {
            return false;
        }
        true
    }

    /// Whether the person is in what lies beside the thread, in its rows or over them.
    fn is_in_the_evidence(&self, window: &Window, cx: &Context<Self>) -> bool {
        let over = |id: SharedString| *id == *"run-close-evidence" || id.starts_with("run-events-");
        self.evidence_focus.contains_focused(window, cx)
            || self.tab_in_hand(window).is_some()
            || self.focused_control(window).is_some_and(over)
    }

    /// Whether the person is in the side chat, in its rows or around them. Where it covers the run
    /// they are nowhere else, whatever has the focus: nobody signs what they cannot read.
    fn is_in_the_chat(&self, window: &Window, cx: &Context<Self>) -> bool {
        if self.shares.chat == Lies::Over {
            return true;
        }
        let around = |id: &SharedString| {
            id.starts_with("run-chat")
                || id.starts_with("run-suggestion")
                || *id == "run-close-chat"
        };
        let text = self.input(&Field::ChatText);
        self.chat_focus.contains_focused(window, cx)
            || text.is_some_and(|text| text.focus_handle(cx).is_focused(window))
            || self.focused_control(window).is_some_and(|id| around(&id))
    }

    pub(super) fn focused_control(&self, window: &Window) -> Option<SharedString> {
        let mut held = self.handles.iter();
        let found = held.find(|(_, handle)| handle.is_focused(window))?;
        Some(found.0.clone())
    }

    /// Takes a key nobody inside took. Says whether it was one of the window's.
    fn takes(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let stroke = &event.keystroke;
        let held = stroke.modifiers;
        if stroke.key == "enter" && held.secondary(cx) {
            // A key held down is one press, or it would sign what it just opened.
            if !event.is_held {
                self.sends(window, cx);
            }
            return true;
        }
        if stroke.key == "tab" && !held.platform && !held.control && !held.alt {
            self.walk(!held.shift, window, cx);
            return true;
        }
        // The letters of the picker are of its search.
        if self.is_typing(window, cx) || self.is_picking_a_model(cx) {
            return false;
        }
        if let Some(key) = letter(stroke) {
            self.key(key, window, cx);
            return true;
        }
        if held.platform || held.control || held.alt {
            return false;
        }
        if matches!(stroke.key.as_str(), "left" | "right") {
            if self.walks_the_acts(stroke.key == "right", window, cx) {
                return true;
            }
            let section = self.tab_in_hand(window);
            let beside = section.and_then(|it| it.beside(stroke.key == "right"));
            if let Some(section) = beside {
                self.turn_to(section, cx);
            }
            return section.is_some();
        }
        self.scrolls(stroke, window, cx)
    }

    /// Goes from one of what a person does with a part of a card to the other. Tab stops at the
    /// first one alone.
    fn walks_the_acts(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focused = self.focused_control(window);
        let at = focused.as_ref().and_then(|at| at.rsplit_once('#'));
        let Some((row, act)) = at.filter(|(_, act)| [AtPlace::QUOTE, AtPlace::ASK].contains(act))
        else {
            return false;
        };
        let beside = match (act, forward) {
            (AtPlace::QUOTE, true) => Some(control(row, AtPlace::ASK)),
            (AtPlace::ASK, false) => Some(control(row, AtPlace::QUOTE)),
            _ => None,
        };
        // Where nobody writes there is one alone.
        let has_both = self.side_of(&control(row, AtPlace::QUOTE)).is_some();
        if let Some(beside) = beside.filter(|_| has_both) {
            self.handle(&beside, cx).focus(window, cx);
            cx.notify();
        }
        true
    }

    fn tab_in_hand(&self, window: &Window) -> Option<RecordSection> {
        let focused = self.focused_control(window)?;
        let mut sections = RecordSection::ALL.into_iter();
        sections.find(|section| record::tab(*section) == focused)
    }

    // Tab.

    fn walk(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.focused_control(window).map(|at| self.stop_of(at));
        let of = at.as_ref().and_then(|at| self.side_of(at));
        if let Some((at, side)) = at.as_ref().zip(of) {
            if let Some((row, next)) = self.roll(side).beside(at, forward) {
                self.goes_to_a_row(side, row, &next, window, cx);
                return;
            }
        }
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
        // What is painted goes further than what shows. Somebody who comes to a column begins at
        // what they see of it.
        let came = self.focused_control(window);
        let Some(side) = came.and_then(|came| self.side_of(&came)) else {
            return;
        };
        if of == Some(side) {
            return;
        }
        if let Some((row, first)) = self.roll(side).in_sight(forward) {
            self.goes_to_a_row(side, row, &first, window, cx);
        }
    }

    fn goes_to_a_row(
        &mut self,
        side: Side,
        row: usize,
        control: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.roll(side).reveal(row) || side == Side::Chat {
            self.moves_by_hand(side);
        }
        self.handle(control, cx).focus(window, cx);
        cx.notify();
    }

    /// Where Tab stops for the control `id`: what a person does with a part of a card is one stop.
    fn stop_of(&self, id: SharedString) -> SharedString {
        let ask = id.rsplit_once('#').filter(|(_, act)| *act == AtPlace::ASK);
        let quote = ask.map(|(row, _)| control(row, AtPlace::QUOTE));
        quote
            .filter(|stop| self.side_of(stop).is_some())
            .unwrap_or(id)
    }

    fn side_of(&self, id: &str) -> Option<Side> {
        let mut sides = [Side::Thread, Side::Evidence, Side::Chat].into_iter();
        sides.find(|side| self.roll(*side).has_control(id))
    }

    // Scrolling.

    /// Scrolls the column the person is in, or moves the line they point at.
    fn scrolls(&mut self, stroke: &Keystroke, window: &Window, cx: &mut Context<Self>) -> bool {
        let signs = self.handles.get(CONFIRMATION);
        if signs.is_some_and(|it| it.contains_focused(window, cx)) {
            let walked = self.signing.as_ref().is_some_and(|it| it.walk(&stroke.key));
            if walked {
                cx.notify();
            }
            return walked;
        }
        let reads_evidence = self.evidence_focus.contains_focused(window, cx);
        let side = if reads_evidence || self.tab_in_hand(window).is_some() {
            Side::Evidence
        } else if self.chat_focus.contains_focused(window, cx) {
            Side::Chat
        } else if self.thread_focus.contains_focused(window, cx) || self.focus.is_focused(window) {
            Side::Thread
        } else {
            return false;
        };
        let key = stroke.key.as_str();
        let by_line = matches!(key, "up" | "down");
        if by_line && self.reads_code && self.evidence_focus.is_focused(window) {
            self.point_beside(key == "down", stroke.modifiers.shift, cx);
            return true;
        }
        let list = &self.roll(side).list;
        let page: Pixels = list.viewport_bounds().size.height * PAGE;
        let line = px(LINE_STEP * self.zoom);
        match key {
            // It presses the control that has the focus.
            "space" if self.focused_control(window).is_some() => return false,
            "down" => list.scroll_by(line),
            "up" => list.scroll_by(-line),
            "pagedown" => list.scroll_by(page),
            "pageup" => list.scroll_by(-page),
            "space" if stroke.modifiers.shift => list.scroll_by(-page),
            "space" => list.scroll_by(page),
            "home" => {
                list.pause_following_tail();
                self.roll(side).go_to(0);
            }
            "end" if side == Side::Thread => self.thread.go_to_the_end(),
            "end" => list.scroll_to_end(),
            _ => return false,
        }
        self.moves_by_hand(side);
        cx.notify();
        true
    }

    /// The person took the column elsewhere with the keyboard, so it holds no place for them.
    fn moves_by_hand(&self, side: Side) {
        match side {
            Side::Thread => self.cards.lets_go()(),
            Side::Chat => self.holds_the_question.set(false),
            Side::Evidence => {}
        }
    }

    /// Points at the line after the one pointed at, or before it, and with Shift at both.
    fn point_beside(&self, forward: bool, extends: bool, cx: &mut Context<Self>) {
        let pointed = self.screen(cx).and_then(RunScreen::pointed).cloned();
        let rows = self.evidence.rows().iter().enumerate();
        let places = rows.flat_map(|(at, row)| {
            let places = row.piece.places().into_iter();
            places.map(move |place| (at, place))
        });
        let lines: Vec<(usize, Pointed)> = places.collect();
        let ends = pointed.as_ref().and_then(|pointed| {
            let last = pointed.passage?.end;
            lines.iter().position(|(_, place)| {
                let holds = |at: Passage| (at.start..=at.end).contains(&last);
                let same = place.part == pointed.part && place.removed == pointed.removed;
                same && place.passage.is_some_and(holds)
            })
        });
        let next = match ends {
            Some(at) if forward => Some(at + 1),
            Some(at) => at.checked_sub(1),
            None => {
                let first = self.evidence.shown().start;
                lines.iter().position(|(row, _)| *row >= first)
            }
        };
        let Some((row, place)) = next.and_then(|next| lines.get(next)) else {
            return;
        };
        let place = match &pointed {
            Some(pointed) if extends => reaching(pointed, place),
            _ => place.clone(),
        };
        self.point(Some(place), cx);
        self.evidence.reveal(*row);
    }

    fn copy_the_lines(&self, cx: &mut Context<Self>) {
        let Some(pointed) = self.screen(cx).and_then(RunScreen::pointed) else {
            return;
        };
        let rows = self.evidence.rows().iter();
        let lines = rows.flat_map(|row| row.piece.lines());
        let lines: Vec<&str> = lines
            .filter(|line| line.is_in(pointed))
            .map(|line| &*line.text)
            .collect();
        if !lines.is_empty() {
            Self::copy(lines.join("\n"), cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(opened: &[bool]) -> Vec<OpenPlace> {
        let named = opened.iter().enumerate().map(|(at, opened)| OpenPlace {
            evidence: file(at),
            opened: *opened,
        });
        named.collect()
    }

    fn file(at: usize) -> Evidence {
        Evidence::File {
            path: format!("{at}.rs"),
        }
    }

    #[test]
    fn a_place_goes_after_another_and_stops_at_both_ends() {
        let all = places(&[true, true]);
        assert_eq!(place_beside(&all, None, true), Some(file(0)));
        assert_eq!(place_beside(&all, None, false), Some(file(0)));
        assert_eq!(place_beside(&all, Some(&file(0)), true), Some(file(1)));
        assert_eq!(place_beside(&all, Some(&file(1)), true), None);
        assert_eq!(place_beside(&all, Some(&file(0)), false), None);
        assert_eq!(place_beside(&[], None, true), None);
    }

    #[test]
    fn what_nobody_opened_comes_round() {
        let some = places(&[false, true, false]);
        assert_eq!(next_unopened(&some, None), Some(file(0)));
        assert_eq!(next_unopened(&some, Some(&file(0))), Some(file(2)));
        assert_eq!(next_unopened(&some, Some(&file(2))), Some(file(0)));
        assert_eq!(next_unopened(&places(&[true]), None), None);
    }

    #[test]
    fn a_letter_behind_another_key_counts_as_what_it_writes() {
        let stroke = |source: &'static str| Keystroke::parse(source).expect("a keystroke");
        assert_eq!(letter(&stroke("n")), Some(Key::NextUnopened));
        assert_eq!(letter(&stroke("cmd-n")), None);
        assert_eq!(letter(&stroke("ctrl-a")), None);
        let mut bracket = stroke("alt-^");
        bracket.key_char = Some("[".to_string());
        assert_eq!(letter(&bracket), Some(Key::Record));
    }
}
