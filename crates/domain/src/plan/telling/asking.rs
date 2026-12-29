//! What the run asks a person about one step of a plan: before it starts, and whether it is done
//! when somebody else does it.
//!
//! Every place that shows such a question reads it here: the thread, the box that answers it, the
//! inbox, a notice, the command line. The words are the plan's own. Its order becomes a question
//! by its mark and is not written again.

use std::collections::BTreeSet;

use super::super::figures::sentence;
use super::super::work::PlanWork;
use super::super::{PlanDocument, PlanStep};
use super::{numbered, small};
use crate::event::DecisionKind;
use crate::id::TaskId;
use crate::model::capital;

/// A question about one step, as a person reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepQuestion {
    /// `Let go of the old table?`, `Is step 3 done?`
    pub asks: String,
    /// What to look at to answer: `After 4 days with no difference.`
    pub detail: Option<String>,
    /// What leaving the step out does: `Steps 7 and 8 stay undone.`
    pub without_it: String,
    /// What a yes came to, for whoever reads it later: `Go ahead with step 7`, `Step 3 is done`.
    pub once_said_yes: String,
}

impl StepQuestion {
    /// `None` for a decision of any other kind, and for a step the plan of `work` does not have.
    #[must_use]
    pub fn of(work: &PlanWork<'_>, step: &TaskId, kind: DecisionKind) -> Option<Self> {
        let plan = work.plan();
        let planned = plan.step(step)?;
        let number = plan.number(step)?;
        let (asks, detail, once_said_yes) = match kind {
            DecisionKind::StartStep => {
                let ask = planned.ask_first.as_ref()?;
                (
                    format!("{}?", order(&ask.what)),
                    ask.when
                        .as_deref()
                        .map(|when| sentence(&capital(when.trim()))),
                    format!("Go ahead with step {number}"),
                )
            }
            DecisionKind::StepDone => (
                format!("Is step {number} done?"),
                Some(what_it_is(planned)),
                format!("Step {number} is done"),
            ),
            _ => return None,
        };
        Some(Self {
            asks,
            detail,
            without_it: stay_undone(plan, &work.undone_without(step)),
            once_said_yes,
        })
    }
}

/// What a person does before a step, with no mark after it: `Let go of the old table`.
pub(super) fn order(what: &str) -> &str {
    what.trim().trim_end_matches(['.', '?'])
}

/// What the plan says of a step somebody else does, for who answers whether it is done.
fn what_it_is(step: &PlanStep) -> String {
    let mut says = vec![sentence(&step.title), sentence(&step.does)];
    if let Some(who) = &step.who {
        let does = if who == "You" { "do" } else { "does" };
        says.push(sentence(&format!("{who} {does} it")));
    }
    if let Some(leaves) = &step.leaves {
        says.push(sentence(&format!("It leaves {}", small(leaves))));
    }
    says.join(" ")
}

/// `Steps 7 and 8 stay undone.`
fn stay_undone(plan: &PlanDocument, steps: &BTreeSet<TaskId>) -> String {
    let steps = numbers(plan, steps);
    let stay = if steps.len() == 1 { "stays" } else { "stay" };
    format!("{} {stay} undone.", numbered(&steps, true))
}

/// `Steps 7 and 8 were left out`, of all that stays undone because somebody left one out.
#[must_use]
pub fn were_left_out(plan: &PlanDocument, steps: &BTreeSet<TaskId>) -> String {
    let steps = numbers(plan, steps);
    let were = if steps.len() == 1 { "was" } else { "were" };
    format!("{} {were} left out", numbered(&steps, true))
}

/// The numbers people know `steps` by, in the plan's order.
pub(super) fn numbers(plan: &PlanDocument, steps: &BTreeSet<TaskId>) -> Vec<usize> {
    let numbered = plan.steps.iter().zip(1..);
    let these = numbered.filter(|(step, _)| steps.contains(&step.id));
    these.map(|(_, number)| number).collect()
}
