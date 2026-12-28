//! What opens beside the card: a step, how each one is proven, what it touches, what it costs and
//! where it comes from.

use super::super::card::{
    AmountBar, CapView, CostPane, MoneyView, PlanBlock, PlanBlockBody, PlanPanes, Share,
    SourcesPane, StepPane, StepRef, TouchRow, TouchesPane, UndoSays,
};
use super::super::figures::{counted, money};
use super::super::forecast::{Forecast, WorkCost};
use super::super::schedule::Slot;
use super::super::{Amount, Budget, PlanPlace, PlanStep, Touch};
use super::facts::{dollars, everybody, Cost};
use super::{block, Teller, Telling};
use crate::document::Part;

/// What the panes say that only the run knows.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    /// Whether a file was there when the run started.
    pub in_base: &'a dyn Fn(&str) -> bool,
    /// Who wrote the plan: `planner · Opus 5.6 · in 1 min 12 s`.
    pub planned_by: Option<&'a str>,
}

impl Telling<'_> {
    #[must_use]
    pub fn panes(&self, around: Around<'_>) -> PlanPanes {
        let teller = Teller::of(self);
        PlanPanes {
            steps: self
                .plan
                .steps
                .iter()
                .map(|step| teller.pane(step))
                .collect(),
            touches: teller.touches_pane(around),
            cost: teller.cost_pane(),
            sources: SourcesPane {
                read: self
                    .plan
                    .sources
                    .read
                    .iter()
                    .map(|it| super::as_code(it))
                    .collect(),
                missed: self.plan.sources.missed.clone(),
                planned_by: around.planned_by.map(str::to_owned),
            },
        }
    }
}

impl Teller<'_> {
    fn pane(&self, step: &PlanStep) -> StepPane {
        let number = self.number(&step.id);
        let about = |steps: &[crate::id::TaskId]| steps.contains(&step.id);
        let slot: Option<&Slot> = self.line.schedule.slot(&step.id);
        let after = match (self.left_out_says(&step.id), self.after(step)) {
            (Some(left_out), _) => left_out,
            (None, nothing) if nothing.is_empty() => "waits for nothing".to_owned(),
            (None, after) => after.join(", "),
        };
        let who = step
            .who
            .clone()
            .unwrap_or_else(|| self.builder().to_owned());
        let (undo, says) = self.undo_of(step);
        let risks = self.of.plan.risks.iter().filter(|risk| about(&risk.steps));
        let choices = self
            .of
            .plan
            .choices
            .iter()
            .filter(|choice| about(&choice.steps));
        StepPane {
            step: self.step_ref(&step.id).unwrap_or(StepRef {
                id: step.id.clone(),
                number: 0,
            }),
            title: format!("{number}. {}", step.title),
            does: step.does.clone(),
            says: [Some(who), self.when(step, slot), Some(after)]
                .into_iter()
                .flatten()
                .collect(),
            undo: UndoSays { undo, says },
            wording: step.wording.clone(),
            leaves: step.leaves.clone(),
            risks: risks
                .map(|risk| {
                    let what = risk.what.trim_end_matches('.');
                    format!("{what}. {} {}", risk.shows, risk.then)
                })
                .collect(),
            choices: choices
                .map(|choice| format!("{} {}.", choice.question, choice.picked.name))
                .collect(),
            left_out: self.left_out_why(&step.id),
            also: self
                .progress_of(&step.id)
                .map_or_else(Vec::new, |progress| {
                    progress.also.iter().map(|file| file.view()).collect()
                }),
        }
    }

    fn touches_pane(&self, around: Around<'_>) -> TouchesPane {
        let plan = self.of.plan;
        let mut rows: Vec<TouchRow> = Vec::new();
        for step in &plan.steps {
            if self.left_out.contains(&step.id) {
                continue;
            }
            // A step that names no change still says where it may write.
            let places = step.scope.iter().filter(|_| step.changes.is_empty());
            rows.extend(places.map(|place| TouchRow {
                says: "may change".to_owned(),
                touch: Touch::Changes,
                what: place.clone(),
                note: Some("where it may write".to_owned()),
                steps: self.step_ref(&step.id).into_iter().collect(),
            }));
            for change in &step.changes {
                let this = self.step_ref(&step.id);
                if let Some(row) = rows.iter_mut().find(|row| row.what == change.at) {
                    let new = this.filter(|this| !row.steps.contains(this));
                    row.steps.extend(new);
                    continue;
                }
                let touch = match (around.in_base)(&change.at) {
                    true => Touch::Changes,
                    false => Touch::New,
                };
                rows.push(TouchRow {
                    says: touch.to_string(),
                    touch,
                    what: change.at.clone(),
                    note: Some(change.what.clone()),
                    steps: this.into_iter().collect(),
                });
            }
        }
        rows.extend(self.rows_not_in_the_plan());
        let outside = plan.outside.iter().map(|outside| TouchRow {
            says: outside.touch.to_string(),
            touch: outside.touch,
            what: outside.what.clone(),
            note: Some(outside.note.clone()),
            steps: self.refs(&outside.steps),
        });
        let nothing = plan.outside.is_empty();
        TouchesPane {
            rows,
            outside: outside.collect(),
            nothing_outside: nothing.then(|| "Nothing outside this repository.".to_owned()),
        }
    }

    fn cost_pane(&self) -> CostPane {
        let plan = self.of.plan;
        let says = |title: &str, notes: Vec<String>| CostPane {
            title: title.to_owned(),
            rows: Vec::new(),
            notes,
        };
        let cost = match (self.cost_of(plan), &plan.money) {
            (_, Some(budget)) => {
                return CostPane {
                    title: budget.title.clone(),
                    rows: self.budget_rows(budget),
                    notes: budget_note(budget).into_iter().collect(),
                };
            }
            (Cost::Hidden, _) => {
                let note = "Prices are not shown on this machine.".to_owned();
                return says("What it costs", vec![note]);
            }
            (Cost::Nothing | Cost::Paid { .. }, _) => {
                return says("What it costs", vec!["Nothing it names.".to_owned()]);
            }
            (cost @ (Cost::Work(_) | Cost::Unknown(_)), None) => cost,
        };
        let forecast = self.of.forecast.filter(|_| plan.starts.is_none());
        let known = forecast.and_then(|it| Some((it, it.cost(self.of.said(plan))?)));
        let spent = self.progress().and_then(|progress| progress.spent);
        if self.is_over() || spent.is_some() {
            let planned = match (known, cost) {
                (Some((forecast, cost)), _) => Some(format!(
                    "Planned about {}, from {}.",
                    dollars(cost.whole()),
                    last_runs(forecast)
                )),
                (None, Cost::Work(cost)) => {
                    Some(format!("Planned about {} by the planner.", dollars(cost)))
                }
                (None, _) => None,
            };
            let spent = spent.map(|spent| money("$", spent));
            let title = match &spent {
                Some(spent) if self.is_over() => format!("It cost {spent}"),
                Some(spent) => format!("{spent} so far"),
                None => "What it cost".to_owned(),
            };
            let unknown = spent.is_none();
            let unknown = unknown.then(|| "Its price was not reported.".to_owned());
            return says(&title, unknown.into_iter().chain(planned).collect());
        }
        match (known, cost) {
            (Some((forecast, cost)), _) => work_pane(forecast, cost),
            (None, Cost::Unknown(why)) => {
                says("What it costs", vec![format!("Nobody knows yet: {why}.")])
            }
            (None, Cost::Work(cost)) => says(
                &format!("About {}", dollars(cost)),
                vec!["Estimated by the planner.".to_owned()],
            ),
            (None, Cost::Paid { .. } | Cost::Hidden | Cost::Nothing) => {
                says("What it costs", Vec::new())
            }
        }
    }

    pub(super) fn money(&self) -> Option<PlanBlock> {
        let budget = self.of.plan.money.as_ref()?;
        let sign = budget.currency.as_str();
        let whole = everybody(budget.total, budget.people);
        let cap = budget.at_most.map(|most| {
            let left = most.hundredths().saturating_sub(whole.hundredths());
            let left = money(sign, Amount::from_hundredths(left));
            let says = format!("{left} to spare · {} at most", money(sign, most));
            CapView {
                used: bar(whole, most.hundredths()),
                // The rows under it are for one of them.
                says: match budget.people {
                    Some(people) => format!("For all {people}: {says}"),
                    None => says,
                },
            }
        });
        let body = PlanBlockBody::Money(MoneyView {
            title: budget.title.clone(),
            cap,
            rows: self.budget_rows(budget),
            note: budget_note(budget),
            place: PlanPlace::from(Part::Money),
        });
        Some(block("money", Some("Money"), body))
    }

    fn budget_rows(&self, budget: &Budget) -> Vec<AmountBar> {
        let largest = budget.rows.iter().map(|row| row.amount.hundredths()).max();
        let rows = budget.rows.iter().map(|row| AmountBar {
            what: row.what.clone(),
            steps: self.refs(&row.steps),
            bar: bar(row.amount, largest.unwrap_or(0)),
            amount: money(&budget.currency, row.amount),
        });
        rows.collect()
    }
}

fn budget_note(budget: &Budget) -> Option<String> {
    let after = budget.after.as_ref()?;
    Some(format!("Then {}.", after.trim_end_matches('.')))
}

/// What the work of a plan costs by what earlier runs cost, in its two parts.
fn work_pane(forecast: &Forecast, cost: WorkCost) -> CostPane {
    let parts = [
        ("The steps", cost.steps),
        ("What comes after them", cost.after),
    ];
    let parts = parts
        .into_iter()
        .filter(|(_, amount)| amount.hundredths() > 0);
    let largest = parts.clone().map(|(_, amount)| amount.hundredths()).max();
    let rows = parts.map(|(what, amount)| AmountBar {
        what: what.to_owned(),
        steps: Vec::new(),
        bar: bar(amount, largest.unwrap_or(0)),
        amount: format!("about {}", dollars(amount)),
    });
    CostPane {
        title: format!("What the {} pays for", dollars(cost.whole())),
        rows: rows.collect(),
        notes: vec![format!("From {}.", last_runs(forecast))],
    }
}

/// `the last 14 runs of this workflow`: the ones that say what the work costs.
fn last_runs(forecast: &Forecast) -> String {
    let runs = counted(forecast.priced(), "run");
    format!("the last {runs} of this workflow")
}

fn bar(amount: Amount, whole: i64) -> Share {
    let count = |hundredths: i64| u64::try_from(hundredths).unwrap_or(0);
    Share::of(count(amount.hundredths()), count(whole))
}
