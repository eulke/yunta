//! What stands beside the card of a plan: one of its steps, or what one of its links leads to.

use yunta_domain::plan::card::{CostPane, SourcesPane, TouchRow, TouchesPane};
use yunta_protocol::thread::RunPlan;
use yunta_render::run_window::evidence::{heading, NO_STEP};

use super::{read, step, Desk};
use crate::run_window::plan::PlanInThread;
use crate::run_window::{Evidence, PlanPage};
use crate::views::run_window::piece::{Telling, Voice, SECTION};
use crate::views::run_window::plan::{OnPlan, PlanRow, PlanSays, Presses, Touched};

/// Around each thing the plan touches: a line stands between two of them.
const AROUND_A_TOUCH: f32 = 7.;

/// Between two bars of what the cost pays for.
const NEXT_AMOUNT: f32 = 8.;

pub(super) fn beside(tell: &mut Telling, desk: &mut Desk, of: PlanInThread, shown: &Evidence) {
    let paper = tell.screen.shelf.plans.get(of.document);
    let Some(held) = read(tell, paper, "the plan") else {
        return;
    };
    let on = OnPlan {
        entry: of.entry.to_string().into(),
        document: of.document.clone(),
    };
    let panes = &held.panes;
    match shown {
        Evidence::Step { step: id, .. } => {
            match panes.steps.iter().find(|pane| pane.step.id == *id) {
                Some(pane) => step::step(tell, desk, &on, &held, pane),
                None => tell.say("missing", 0., Voice::Soft, NO_STEP),
            }
        }
        Evidence::Plan { page, .. } => match page {
            PlanPage::Proofs => proofs(tell, desk, &on, &held),
            PlanPage::Touches => touches(tell, &on, &panes.touches),
            PlanPage::Cost => cost(tell, &on, &panes.cost),
            PlanPage::Sources => sources(tell, &panes.sources),
        },
        _ => {}
    }
}

/// Each step of the plan with what proves it, or why nothing does.
fn proofs(tell: &mut Telling, desk: &mut Desk, on: &OnPlan, read: &RunPlan) {
    let steps = read.panes.steps.iter().filter_map(|pane| {
        let mut planned = read.plan.steps.iter();
        let planned = planned.find(|step| step.id == pane.step.id)?;
        let says = !planned.criteria.is_empty() || planned.unproven.is_some();
        says.then_some((&pane.step, planned))
    });
    for (at, (step, planned)) in steps.enumerate() {
        let title = PlanSays::ProofOf {
            step: step.clone(),
            title: planned.title.clone(),
        };
        let mut title = PlanRow::beside(on, title);
        let presses = Presses::of(&tell.screen.window, on);
        title.presses = presses.steps("", [step]).all();
        let title = tell.plan_row(&format!("of:{}", step.id), title);
        tell.add(title.above(if at == 0 { 0. } else { SECTION }));
        if let Some(why) = &planned.unproven {
            let name = format!("unproven:{}", step.id);
            tell.say(&name, 4., Voice::Body, why.clone());
        }
        step::what_proves_it(tell, desk, on, read, planned);
    }
}

/// Every file the plan touches and everything outside of the repository, with the step that does.
fn touches(tell: &mut Telling, on: &OnPlan, touches: &TouchesPane) {
    touched(tell, on, "touches", &touches.rows, false);
    if touches.outside.is_empty() && touches.nothing_outside.is_none() {
        return;
    }
    tell.heading("outside", SECTION, heading::OUTSIDE);
    touched(tell, on, "outside", &touches.outside, true);
    if let Some(nothing) = &touches.nothing_outside {
        tell.say("nothing", 4., Voice::Body, nothing.clone());
    }
}

fn touched(tell: &mut Telling, on: &OnPlan, name: &str, rows: &[TouchRow], outside: bool) {
    for (at, row) in rows.iter().enumerate() {
        let says = PlanSays::Touched(Box::new(Touched {
            row: row.clone(),
            outside,
        }));
        let mut put = PlanRow::beside(on, says).bottom(AROUND_A_TOUCH);
        if at > 0 {
            put.air.line = true;
            put.air.under = AROUND_A_TOUCH;
        }
        let presses = Presses::of(&tell.screen.window, on);
        put.presses = presses.steps("", &row.steps).all();
        let put = tell.plan_row(&format!("{name}/{at}"), put);
        tell.add(put);
    }
}

/// What the cost of the plan pays for, and where the figure comes from.
fn cost(tell: &mut Telling, on: &OnPlan, cost: &CostPane) {
    for (at, row) in cost.rows.iter().enumerate() {
        let mut put = PlanRow::beside(on, PlanSays::Amount(Box::new(row.clone())));
        let presses = Presses::of(&tell.screen.window, on);
        put.presses = presses.steps("", &row.steps).all();
        let put = tell.plan_row(&format!("amount:{at}"), put);
        tell.add(put.above(if at == 0 { 0. } else { NEXT_AMOUNT }));
    }
    for (at, note) in cost.notes.iter().enumerate() {
        let above = if at == 0 { 12. } else { 4. };
        tell.say(&format!("note:{at}"), above, Voice::Soft, note.clone());
    }
}

/// What the planner read to write the plan, what it could not, and who it was.
fn sources(tell: &mut Telling, sources: &SourcesPane) {
    tell.items("read", heading::READ, &sources.read, false);
    tell.items("missed", heading::MISSED, &sources.missed, false);
    if let Some(by) = &sources.planned_by {
        tell.heading("by", SECTION, heading::PLANNED_BY);
        tell.say("by/who", 4., Voice::Body, by.clone());
    }
}
