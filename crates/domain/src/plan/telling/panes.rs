//! What opens beside the card: a step, how each one is proven, what it touches, what it costs and
//! where it comes from.

use std::collections::{BTreeMap, BTreeSet};

use super::super::card::{
    AmountBar, CapView, CostPane, MoneyView, PlanBlock, PlanBlockBody, PlanPanes, Share,
    SourcesPane, StepPane, TouchRow, TouchesPane, UndoSays,
};
use super::super::difference::MOST_APART;
use super::super::figures::{money, sentence};
use super::super::forecast::{Forecast, WorkCost};
use super::super::schedule::Slot;
use super::super::{Amount, Budget, PlanPlace, PlanStep, Touch};
use super::facts::{dollars, everybody, Cost};
use super::steps::no_number;
use super::{block, Teller, Telling};
use crate::breakdown::counted;
use crate::document::Part;
use crate::outside_plan::{held_by, named_by_a_step, place_holds, untold_by_a_step};
use crate::path_pattern::{is_one_file, Places};
use crate::run_change::{FileFate, TouchedFile};
use crate::spend::{tokens_reading, Measure};

/// What the panes say that only the run knows.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    /// Whether a file was there when the run started.
    pub in_base: &'a dyn Fn(&str) -> bool,
    /// Who wrote the plan: `planner · Opus 5.6 · in 1 min 12 s`.
    pub planned_by: Option<&'a str>,
}

/// What a step does with a file, as its row says it.
type Does = (&'static str, Touch);

const ITS_PROOF: &str = "its proof";

/// What came of the files a plan names, once it is built.
struct Came<'a> {
    /// By the name a step tells its change by.
    fates: BTreeMap<&'a str, FileFate>,
    /// The ones whose change no step tells, by path.
    untold: Vec<TouchedFile>,
}

impl<'a> Came<'a> {
    /// A step can tell of a file that moved by one of its names alone. What became of the other
    /// one is on a row of its own.
    fn of(changed: &'a [TouchedFile], told: &BTreeSet<&str>) -> Self {
        let (mut fates, mut untold) = (BTreeMap::new(), Vec::new());
        for file in changed {
            if !file.names().any(|name| told.contains(name)) {
                untold.push(file.clone());
                continue;
            }
            for name in file.names() {
                let seen = file.seen_at(name);
                if told.contains(name) {
                    fates.insert(name, seen.fate);
                } else {
                    untold.push(seen);
                }
            }
        }
        untold.sort_by(|one, other| one.path.cmp(&other.path));
        Self { fates, untold }
    }

    fn of_told(&self, file: &str) -> Does {
        let fate = self.fates.get(file);
        fate.map_or(("not changed", Touch::Changes), |fate| became(*fate))
    }
}

const fn became(fate: FileFate) -> Does {
    match fate {
        FileFate::Added => ("added", Touch::New),
        FileFate::Changed => ("changed", Touch::Changes),
        FileFate::Removed => ("removed", Touch::Changes),
    }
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
            step: self.step_ref(&step.id).unwrap_or_else(|| no_number(step)),
            title: format!("{number}. {}", step.title),
            does: step.does.clone(),
            says: [Some(who), self.when(step, slot), Some(after)]
                .into_iter()
                .flatten()
                .collect(),
            undo: UndoSays { undo, says },
            wording: step.wording.clone(),
            changes: step.by_file(),
            leaves: step.leaves.clone(),
            risks: risks
                .map(|risk| format!("{} {} {}", sentence(&risk.what), risk.shows, risk.then))
                .collect(),
            choices: choices
                .map(|choice| format!("{} {}.", choice.question, choice.picked.name))
                .collect(),
            left_out: self.left_out_why(&step.id),
            also: self
                .progress_of(&step.id)
                .map_or_else(Vec::new, |progress| {
                    progress.also.iter().map(|file| file.view(self)).collect()
                }),
        }
    }

    fn touches_pane(&self, around: Around<'_>) -> TouchesPane {
        let plan = self.of.plan;
        let steps = plan.steps.iter();
        let steps = steps.filter(|step| !self.left_out.contains(&step.id));
        let changed = self
            .progress()
            .and_then(|progress| progress.named.as_deref());
        let told = steps.clone().flat_map(|step| &step.changes);
        let told = told.map(|change| change.at.as_str()).collect();
        let came = changed.map(|changed| Came::of(changed, &told));
        let told = steps.clone().flat_map(|step| match &came {
            Some(came) => self.told_rows(step, |file| came.of_told(file)),
            None => self.told_rows(step, |file| match (around.in_base)(file) {
                true => ("changes", Touch::Changes),
                false => ("new", Touch::New),
            }),
        });
        let untold = steps.flat_map(|step| match &came {
            Some(came) => self.untold_files(step, came),
            None => self.untold_places(step, around),
        });
        let mut rows: Vec<TouchRow> = Vec::new();
        for row in told.chain(untold) {
            let Some(known) = rows.iter_mut().find(|known| known.what == row.what) else {
                rows.push(row);
                continue;
            };
            for step in row.steps {
                if !known.steps.contains(&step) {
                    known.steps.push(step);
                }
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
        // Only the files a plan names make the rest of it stay inside: one with no file at all may
        // be about a trip, and what its author left out of it nobody knows.
        let nothing = match rows.is_empty() {
            true => "Nothing it names.",
            false => "Nothing outside this repository.",
        };
        let nothing_outside = plan.outside.is_empty().then(|| nothing.to_owned());
        TouchesPane {
            rows,
            outside: outside.collect(),
            nothing_outside,
        }
    }

    /// The changes that the plan tells of a step.
    fn told_rows(&self, step: &PlanStep, does: impl Fn(&str) -> Does) -> Vec<TouchRow> {
        let changes = step.changes.iter();
        let rows = changes.map(|change| {
            let note = Some(change.what.clone());
            self.touch_row(step, does(&change.at), &change.at, note)
        });
        rows.collect()
    }

    /// The rest of what the plan names for a step: its proofs, and the places it may write in.
    fn untold_places(&self, step: &PlanStep, around: Around<'_>) -> Vec<TouchRow> {
        let ahead = self.of.proofs.and_then(|proofs| proofs.tasks.get(&step.id));
        let ahead = ahead.into_iter().flat_map(|ahead| &ahead.files);
        let ahead: BTreeSet<&str> = ahead.map(|file| file.path.as_str()).collect();
        let proofs = self.of.proof_files(step);
        let is_told = |file: &str| step.changes.iter().any(|change| change.at == file);
        let mut places: Vec<&str> = proofs.iter().copied().filter(|it| !is_told(it)).collect();
        places.extend(untold_by_a_step(step).filter(|place| !proofs.contains(place)));
        let rows = places.into_iter().map(|place| {
            let is_new = is_one_file(place) && !(around.in_base)(place);
            let does = match (is_new, ahead.contains(place)) {
                (true, _) => ("new", Touch::New),
                (false, true) => ("changes", Touch::Changes),
                (false, false) => ("may change", Touch::Changes),
            };
            let note = match proofs.contains(place) {
                true => ITS_PROOF,
                false => "where it may write",
            };
            self.touch_row(step, does, place, Some(note.to_owned()))
        });
        rows.collect()
    }

    /// What came of that rest: the files of it that did change.
    fn untold_files(&self, step: &PlanStep, came: &Came<'_>) -> Vec<TouchRow> {
        let named = Places::read(&named_by_a_step(step, self.of.proofs));
        let mut by_place: BTreeMap<Option<&str>, Vec<&TouchedFile>> = BTreeMap::new();
        let scope = step
            .scope
            .iter()
            .map(|place| (place.as_str(), held_by(place)));
        let scope: Vec<(&str, Places)> = scope.collect();
        for file in came.untold.iter().filter(|file| named.hold(&file.path)) {
            let mut places = scope.iter().filter(|(_, held)| held.hold(&file.path));
            let place = places.next().map(|(place, _)| *place);
            by_place.entry(place).or_default().push(file);
        }
        let proofs = self.of.proof_files(step);
        let rows = by_place.into_iter().flat_map(|(place, files)| {
            if let Some(place) = place.filter(|_| files.len() > MOST_APART) {
                let mut told = step.changes.iter();
                let count = match told.any(|change| place_holds(place, &change.at)) {
                    true => counted(files.len(), "more file", "more files"),
                    false => counted(files.len(), "file", "files"),
                };
                return vec![self.touch_row(step, became(FileFate::Changed), place, Some(count))];
            }
            let rows = files.into_iter().map(|file| {
                let is_proof = proofs.contains(file.path.as_str());
                let note = is_proof.then(|| ITS_PROOF.to_owned());
                let was = || file.was.as_ref().map(|was| format!("was {was}"));
                self.touch_row(step, became(file.fate), &file.path, note.or_else(was))
            });
            rows.collect()
        });
        rows.collect()
    }

    fn touch_row(
        &self,
        step: &PlanStep,
        (says, touch): Does,
        what: &str,
        note: Option<String>,
    ) -> TouchRow {
        TouchRow {
            says: says.to_owned(),
            touch,
            what: what.to_owned(),
            note,
            steps: self.step_ref(&step.id).into_iter().collect(),
        }
    }

    fn cost_pane(&self) -> CostPane {
        let plan = self.of.plan;
        match (self.cost_of(plan), &plan.money) {
            (Cost::Paid { .. }, Some(budget)) => {
                let besides = self.agents_say();
                let besides = besides.map(|agents| format!("Besides, {agents}."));
                CostPane {
                    title: budget.title.clone(),
                    rows: self.budget_rows(budget),
                    notes: budget_note(budget).into_iter().chain(besides).collect(),
                }
            }
            (cost, budget) => {
                let mut pane = self.work_cost_pane(cost);
                let nothing_bought = budget.as_ref().map(|budget| {
                    let nothing = money(&budget.currency, budget.total);
                    format!("{}: {nothing}.", budget.title)
                });
                pane.notes.extend(nothing_bought);
                pane
            }
        }
    }

    /// What the agents who build the plan cost.
    fn work_cost_pane(&self, cost: Cost<'_>) -> CostPane {
        let plan = self.of.plan;
        let says = |title: &str, notes: Vec<String>| CostPane {
            title: title.to_owned(),
            rows: Vec::new(),
            notes,
        };
        let cost = match cost {
            Cost::Hidden => {
                let note = "Prices are not shown on this machine.".to_owned();
                return says("What it costs", vec![note]);
            }
            Cost::Nothing | Cost::Paid { .. } => {
                return says("What it costs", vec!["Nothing it names.".to_owned()]);
            }
            cost @ (Cost::Work(_) | Cost::Unknown(_)) => cost,
        };
        let forecast = self.forecast_for(plan);
        let known = forecast.and_then(|it| Some((it, it.cost(self.of.said(plan))?)));
        let spent = self.progress();
        let spent = spent.and_then(|progress| progress.spent.as_ref());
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
            let title = match spent.map(|spent| (&spent.amount, spent.measure)) {
                Some((amount, Measure::Cost)) if self.is_over() => format!("It cost {amount}"),
                Some((amount, Measure::Tokens)) if self.is_over() => format!("It used {amount}"),
                Some((amount, _)) => format!("{amount} so far"),
                None => "What it cost".to_owned(),
            };
            let unpriced = spent.map(|spent| spent.spent.plus(spent.in_progress).unpriced_tokens);
            let unknown = match (spent.map(|spent| spent.measure), unpriced) {
                (Some(Measure::Cost), Some(0)) => None,
                (Some(Measure::Cost), Some(more)) => Some(format!(
                    "{} tokens more have no price.",
                    tokens_reading(more)
                )),
                (Some(Measure::Tokens), _) => Some("They have no price.".to_owned()),
                (_, None) | (None, _) => Some("Its price was not reported.".to_owned()),
            };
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
    let parts = parts.into_iter().filter(|(_, amount)| !amount.is_zero());
    let largest = parts.clone().map(|(_, amount)| amount.micros()).max();
    let rows = parts.map(|(what, amount)| AmountBar {
        what: what.to_owned(),
        steps: Vec::new(),
        bar: Share::of(amount.micros(), largest.unwrap_or(0)),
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
    let runs = counted(forecast.priced(), "run", "runs");
    format!("the last {runs} of this workflow")
}

fn bar(amount: Amount, whole: i64) -> Share {
    let count = |hundredths: i64| u64::try_from(hundredths).unwrap_or(0);
    Share::of(count(amount.hundredths()), count(whole))
}
