//! What a person points at in a card, with the pointer or the keyboard.
//!
//! The parts of a card that are about the same step light up together. What has the fewest steps
//! wins, because the number of one step stands inside the line of several. A part that scrolls away
//! under the pointer never says that the pointer left it, so what is not painted any more is let
//! go of.

use std::collections::BTreeSet;

use gpui::{Context, SharedString, Window};
use yunta_domain::id::TaskId;
use yunta_protocol::thread::ThreadEntry;

use super::piece::{Does, Piece};
use super::plan::{control, AtPlace};
use super::RunWindowView;
use crate::run_window::Evidence;

/// Some steps of the card of one entry. Another round of the plan has steps of the same names.
#[derive(Debug, Clone)]
pub(super) struct Lit {
    pub(super) entry: SharedString,
    pub(super) steps: Vec<TaskId>,
}

impl Lit {
    /// The step that `evidence` shows, in its card.
    pub(super) fn beside(evidence: &Evidence, entries: &[ThreadEntry]) -> Option<Self> {
        let Evidence::Step { step, .. } = evidence else {
            return None;
        };
        Some(Self {
            entry: evidence.plan_in(entries)?.entry.to_string().into(),
            steps: vec![step.clone()],
        })
    }
}

#[derive(Default)]
pub(super) struct Pointing {
    /// What is under the pointer and is about some steps, by the row it is in and its id.
    over: Vec<(SharedString, SharedString, Lit)>,
    lit: Option<Lit>,
    /// The row a person can write on that is under the pointer.
    place: Option<SharedString>,
    /// The row whose acts are, which stand over the end of the row above.
    acts: Option<SharedString>,
    /// The number of a map, by the row the map is in.
    pin: Option<(SharedString, u32)>,
    /// The control the keyboard is at.
    at: Option<SharedString>,
    /// The step that is open beside its card.
    pub(super) beside: Option<Lit>,
    /// The rows of cards painted since the last look.
    painted: BTreeSet<SharedString>,
}

impl Pointing {
    pub(super) fn paints(&mut self, row: &SharedString) {
        self.painted.insert(row.clone());
    }

    pub(super) fn is_lit(&self, entry: &SharedString, step: &TaskId) -> bool {
        let lit = self.lit.as_ref().filter(|lit| lit.entry == *entry);
        lit.is_some_and(|lit| lit.steps.contains(step))
    }

    /// Whether what a person does with the row shows: they point at it, or their keyboard is there.
    pub(super) fn shows_the_acts_of(&self, row: &SharedString) -> bool {
        let here = |held: &Option<SharedString>| held.as_ref() == Some(row);
        let at = |act: &str| self.at.as_ref() == Some(&control(row, act));
        here(&self.place) || here(&self.acts) || at(AtPlace::QUOTE) || at(AtPlace::ASK)
    }

    /// Whether a press now is on what a person does with some words, which stay selected.
    pub(super) const fn is_on_acts(&self) -> bool {
        self.acts.is_some()
    }

    pub(super) fn is_the_keyboard_at(&self, control: &SharedString) -> bool {
        self.at.as_ref() == Some(control)
    }

    pub(super) fn is_at_pin(&self, row: &SharedString, pin: u32) -> bool {
        let at = self.pin.as_ref();
        at.is_some_and(|(held, number)| held == row && *number == pin)
    }
}

/// Turns `held` into `row` when the pointer comes `over` it, and lets go when it leaves.
fn turn(held: &mut Option<SharedString>, row: &SharedString, over: bool) -> bool {
    let is_here = held.as_ref() == Some(row);
    if over != is_here {
        *held = over.then(|| row.clone());
    }
    over != is_here
}

impl RunWindowView {
    pub(super) fn points_at_steps(
        &mut self,
        row: &SharedString,
        id: &SharedString,
        steps: Option<Lit>,
        cx: &mut Context<Self>,
    ) {
        self.pointing.over.retain(|(_, held, _)| held != id);
        if let Some(steps) = steps {
            self.pointing.over.push((row.clone(), id.clone(), steps));
        }
        cx.notify();
    }

    pub(super) fn points_at_place(
        &mut self,
        row: &SharedString,
        over: bool,
        cx: &mut Context<Self>,
    ) {
        if turn(&mut self.pointing.place, row, over) {
            cx.notify();
        }
    }

    pub(super) fn points_at_acts(
        &mut self,
        row: &SharedString,
        over: bool,
        cx: &mut Context<Self>,
    ) {
        if turn(&mut self.pointing.acts, row, over) {
            cx.notify();
        }
    }

    pub(super) fn points_at_pin(
        &mut self,
        row: &SharedString,
        pin: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let pin = pin.map(|pin| (row.clone(), pin));
        if self.pointing.pin != pin {
            self.pointing.pin = pin;
            cx.notify();
        }
    }

    /// Finds what is lit in this paint.
    pub(super) fn looks_where_a_person_points(&mut self, window: &Window) {
        let painted = std::mem::take(&mut self.pointing.painted);
        let here = |row: &SharedString| painted.contains(row);
        self.pointing.over.retain(|(row, ..)| here(row));
        self.pointing.place = self.pointing.place.take().filter(here);
        self.pointing.acts = self.pointing.acts.take().filter(here);
        self.pointing.pin = (self.pointing.pin.take()).filter(|(row, _)| here(row));
        let by_keyboard = window.last_input_was_keyboard();
        self.pointing.at = by_keyboard.then(|| self.focused_control(window)).flatten();

        let pointed = self.pointing.over.iter();
        let pointed = pointed.min_by_key(|(_, _, lit)| lit.steps.len());
        let lit = pointed.map(|(_, _, lit)| lit.clone());
        let lit = lit.or_else(|| self.step_of_control(self.pointing.at.as_ref()?));
        self.pointing.lit = lit.or_else(|| self.pointing.beside.clone());
    }

    /// The step the control `id` opens.
    fn step_of_control(&self, id: &SharedString) -> Option<Lit> {
        let mut rolls = [&self.thread, &self.evidence].into_iter();
        let row = rolls.find_map(|roll| roll.row(roll.row_of(id)?))?;
        let Piece::Plan(plan) = &*row.piece else {
            return None;
        };
        let name = id.rsplit_once('#')?.1;
        match &plan.press(name)?.does {
            Does::Show(Evidence::Step { step, .. }, _) => Some(Lit {
                entry: plan.on.entry.clone(),
                steps: vec![step.clone()],
            }),
            _ => None,
        }
    }
}
