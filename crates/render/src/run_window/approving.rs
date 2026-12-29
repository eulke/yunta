//! Where a person says yes to a plan: how far the run goes by itself from there, and the ways it
//! can go for this plan alone.
//!
//! The daemon words all of it and says which ways are open ([`PlanApproval`]). The window holds
//! which one the person picked and whether they look at the options, shows the line of that one,
//! and sends it with the answer that says yes and with no other.
//!
//! What is in force is nothing picked, so whoever comes back to it leaves no trace of a choice. A
//! way that the daemon no longer offers falls back to it too, and a confirmation that stood for
//! that way closes, as for anything else that changes under it.

use yunta_domain::outside_plan::Choice;
use yunta_domain::plan::approval::{HowFar, LeewayOption, PlanApproval};

use super::*;

/// What a person does with the line that says how far the run goes by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeewayAct {
    /// Opens the options, or closes them.
    Show(bool),
    /// Picks one. They stay open: a screen closes them after a pick with the mouse.
    Pick(Choice),
}

/// How far the run goes by itself once the plan is approved, under the heading of the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeewayField {
    /// Its [`HowFar::opens`] is the control: it opens the options and closes them.
    pub line: HowFar,
    /// The options, while they are open.
    pub options: Option<LeewayOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeewayOptions {
    /// `Only for this plan`.
    pub title: String,
    pub rows: Vec<LeewayRow>,
}

/// One way for the run to go on. Exactly one of them is picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeewayRow {
    pub choice: Choice,
    pub name: String,
    pub says: String,
    pub picked: bool,
    /// Why nobody can pick it here.
    pub blocked: Option<String>,
}

/// What a person picked for the plan of one decision.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Picking {
    /// `None` leaves what is in force.
    picked: Option<Choice>,
    is_open: bool,
}

impl Picking {
    /// The option of `approval` they picked, when it is another than the one in force.
    fn option<'a>(&self, approval: &'a PlanApproval) -> Option<&'a LeewayOption> {
        let picked = self.picked?;
        let mut options = approval.options.iter();
        options
            .find(|option| option.choice == picked && !option.in_force && option.blocked.is_none())
    }

    fn field(&self, approval: &PlanApproval) -> LeewayField {
        let picked = self.option(approval);
        let how_far = picked.map_or(&approval.how_far, |option| &option.how_far);
        let row = |option: &LeewayOption| LeewayRow {
            choice: option.choice,
            name: option.name.clone(),
            says: option.says.clone(),
            picked: picked.map_or(option.in_force, |picked| picked == option),
            blocked: option.blocked.clone(),
        };
        LeewayField {
            line: HowFar {
                // The title over the options says it already.
                only_here: how_far.only_here.clone().filter(|_| !self.is_open),
                ..how_far.clone()
            },
            options: self.is_open.then(|| LeewayOptions {
                title: approval.title.clone(),
                rows: approval.options.iter().map(row).collect(),
            }),
        }
    }
}

/// What `view` says of a yes, when `option` is one.
pub(crate) fn approved_by<'a>(
    view: &'a DecisionView,
    option: &OptionId,
) -> Option<&'a PlanApproval> {
    let approval = view.approval.as_ref();
    approval.filter(|approval| approval.yes.contains(option))
}

impl RunWindow {
    pub(super) fn approval_of(&self, decision: &DecisionId) -> Option<&PlanApproval> {
        self.desks.get(decision)?.view.as_ref()?.approval.as_ref()
    }

    pub(super) fn leeway_field(&self, decision: &DecisionId) -> Option<LeewayField> {
        let approval = self.approval_of(decision)?;
        Some(self.desks.get(decision)?.picking.field(approval))
    }

    /// What they picked for the plan that `option` of `view` approves.
    pub(super) fn picked_with<'a>(
        &self,
        view: &'a DecisionView,
        option: &OptionId,
    ) -> Option<&'a LeewayOption> {
        let approval = approved_by(view, option)?;
        self.desks.get(&view.id)?.picking.option(approval)
    }

    pub(super) fn leeway_act(&mut self, act: LeewayAct) -> Reaction {
        let decision = self.decision_in_the_box().cloned();
        let Some(decision) = decision.filter(|_| self.confirming.is_none()) else {
            return Reaction::default();
        };
        let desk = self.desk(&decision);
        let approval = desk.view.as_ref().and_then(|view| view.approval.as_ref());
        let Some(approval) = approval else {
            return Reaction::default();
        };
        match act {
            LeewayAct::Show(open) => desk.picking.is_open = open,
            LeewayAct::Pick(choice) => {
                let mut options = approval.options.iter();
                let offered =
                    options.any(|option| option.choice == choice && option.blocked.is_none());
                if offered {
                    desk.picking.picked = Some(choice);
                }
            }
        }
        Reaction::default()
    }
}
