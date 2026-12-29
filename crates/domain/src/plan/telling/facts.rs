//! The four facts of a plan: how long, how much, what it touches and how far it goes back.
//!
//! They always come in that order and all four are there. A number says where it comes from in the
//! small line under it, so a guess is never read as a promise. Once the plan is built the same
//! four are its receipt.

use std::collections::BTreeSet;

use super::super::card::{PlanEvidence, PlanFact, UndoLook};
use super::super::figures::{
    key_date, late, length, money, plural, rough, to_spare, weekday, whole_day, Range, Scale,
};
use super::super::forecast::{Forecast, Pace};
use super::super::schedule::{moment, Lived, Schedule};
use super::super::{Amount, Budget, PlanDocument, PlanStep, Touch, Undo};
use super::{enumeration, Stands, Teller};
use crate::breakdown::counted;
use crate::grant::grouped;
use crate::id::SECS_PER_DAY;
use crate::spend::{Measure, Prices, Usd};

/// The sign of what the agents' work costs: every provider's price is in dollars.
const DOLLAR: &str = "$";

/// A number of the plan, and where it comes from.
struct Estimate {
    value: String,
    small: String,
}

/// What a plan costs, by what is known of it.
pub(super) enum Cost<'a> {
    /// What it pays for, which its author knows.
    Paid { sign: &'a str, amount: Amount },
    /// The work of the agents, which nobody knows before.
    Work(Usd),
    /// The same with nothing to count it by, and why.
    Unknown(&'static str),
    /// The same on a machine that says no prices.
    Hidden,
    /// It pays for nothing and no agent builds it.
    Nothing,
}

/// What a round did to the cost.
pub(super) enum CostMoved {
    By {
        size: String,
        more: bool,
    },
    /// `€49,300, not $48,300`: one cannot be taken away from the other.
    Another(String),
}

/// How many files a plan touches.
struct Files {
    count: String,
    /// What goes under it: `and their tests`.
    note: Option<String>,
    /// The two together, after something else: `14 files, 4 not in the plan`.
    among: String,
}

impl Cost<'_> {
    /// `$48,300`, `about $1.40`. `None` when there is no number.
    fn says(&self) -> Option<String> {
        match self {
            Self::Paid { sign, amount } => Some(money(sign, *amount)),
            Self::Work(amount) => Some(format!("about {}", dollars(*amount))),
            Self::Unknown(_) | Self::Hidden | Self::Nothing => None,
        }
    }
}

impl Teller<'_> {
    pub(super) fn time(&self) -> PlanFact {
        let planned = self.planned_time(self.of.plan);
        let value = &planned.value;
        let was = self.of.before.filter(|_| self.is_a_proposal());
        let was = was.map(|before| self.planned_time(before.plan).value);
        let was = was.filter(|was| was != value);
        let changed = was.is_some();
        let small = was.map_or(planned.small, |was| format!("was {was}"));
        let date = self.of.plan.date.as_ref();
        let (value, small) = match self.progress() {
            None => (planned.value, small),
            Some(_) if date.is_some() => (planned.value, self.date_holds().unwrap_or(small)),
            Some(progress) if self.is_over() => (length(progress.now), format!("planned {value}")),
            Some(progress) => {
                let so_far = match self.line.scale {
                    Scale::Minutes | Scale::Hours => length(progress.now),
                    Scale::Days | Scale::Week | Scale::Dates => {
                        format!("Day {}", progress.now / SECS_PER_DAY + 1)
                    }
                };
                (so_far, format!("of {value}"))
            }
        };
        PlanFact {
            name: date.map_or("Time", |date| &date.name).to_owned(),
            value,
            small: Some(small),
            changed,
            undo: None,
            evidence: None,
        }
    }

    /// How the date of a plan stands with what already happened: `2 days late`, `4 days to spare`,
    /// `as planned`. `None` for a plan that never kept a day free and is on time.
    fn date_holds(&self) -> Option<String> {
        let date = self.of.plan.date.as_ref()?;
        let line = &self.line;
        // A trip starts weeks after it is paid, so its steps can end later and not move it.
        let holds = line.planned.end.max(moment(self.of.plan, date.on));
        let left = |schedule: &Schedule| {
            let free = schedule.free.as_ref()?;
            to_spare(free.until - free.from, Scale::Dates)
        };
        late(line.schedule.end.saturating_sub(holds)).or_else(|| match self.of.stands {
            Stands::Built(_) => Some("as planned".to_owned()),
            _ => left(&line.schedule)
                .or_else(|| left(&line.planned).map(|_| "no days to spare".to_owned())),
        })
    }

    /// How long a plan takes before anybody works on it.
    fn planned_time(&self, plan: &PlanDocument) -> Estimate {
        if let Some(date) = &plan.date {
            let year = plan.starts.unwrap_or(date.on).year();
            let crew = self.of.crew(Pace::AS_SAID);
            let schedule = Schedule::at(plan, crew, &Lived::default()).unwrap_or_default();
            let kept = schedule.free.as_ref();
            let kept = kept.and_then(|free| to_spare(free.until - free.from, Scale::Dates));
            let lasts = date.until.filter(|until| *until > date.on);
            let small = match (kept, lasts) {
                (Some(kept), _) => kept,
                (None, Some(until)) => format!("{} to {}", weekday(date.on), weekday(until)),
                (None, None) => format!("after {}", length(schedule.end)),
            };
            return Estimate {
                value: key_date(date.on, date.until, year),
                small,
            };
        }
        let value = self.takes(plan).to_string();
        if let Some(forecast) = self.forecast_for(plan) {
            return Estimate {
                value,
                small: format!("from {}", counted(forecast.runs, "past run", "past runs")),
            };
        }
        let asks = match self.asks_of_the_run(plan) {
            0 => String::new(),
            1 => ", and it asks you once".to_owned(),
            2 => ", and it asks you twice".to_owned(),
            many => format!(", and it asks you {many} times"),
        };
        Estimate {
            value,
            small: format!("estimated{asks}"),
        }
    }

    /// How many times the run comes back to a person while it builds `plan`, with the stop after it,
    /// which the steps show too. Zero when only that one is left, and when the run does not build it.
    fn asks_of_the_run(&self, plan: &PlanDocument) -> usize {
        let Some(ahead) = self.of.ahead else {
            return 0;
        };
        // Before a step, and if one that somebody else does is done.
        let of_a_step =
            |step: &PlanStep| usize::from(step.ask_first.is_some()) + usize::from(!step.is_built());
        match plan.steps.iter().map(of_a_step).sum() {
            0 => 0,
            own => own + usize::from(ahead.asks.as_ref().is_some_and(|asks| asks.who == "You")),
        }
    }

    /// How long a plan takes with what the run does after it: by what earlier runs took, or as its
    /// author says.
    fn takes(&self, plan: &PlanDocument) -> Range {
        let end = |pace: Pace| {
            let schedule = Schedule::at(plan, self.of.crew(pace), &Lived::default());
            schedule.map_or(0, |schedule| schedule.end)
        };
        let Some(forecast) = self.forecast_for(plan) else {
            let said = end(Pace::AS_SAID);
            return Range::between(said, said);
        };
        let goes_on = self.of.ahead.is_some_and(|ahead| !ahead.then.is_empty());
        let after = |seconds: u64| if goes_on { seconds } else { 0 };
        Range::between(
            end(forecast.pace.low).saturating_add(after(forecast.after.low)),
            end(forecast.pace.high).saturating_add(after(forecast.after.high)),
        )
    }

    /// How much longer than `was` the plan is, with whether it is longer or shorter. Nothing of one
    /// with a date: that is what it says of its time, and starting sooner makes it no longer.
    pub(super) fn longer_than(&self, was: &PlanDocument) -> Option<(String, bool)> {
        let plan = self.of.plan;
        let dated = plan.date.is_some() || was.date.is_some();
        (!dated).then(|| self.takes(plan).longer_than(self.takes(was)))?
    }

    /// What earlier runs say of `plan`. Nothing of one with dates: a day somebody agreed to is no
    /// guess about the work of the agents.
    pub(super) fn forecast_for(&self, plan: &PlanDocument) -> Option<&Forecast> {
        self.of.forecast.filter(|_| plan.starts.is_none())
    }

    pub(super) fn cost(&self) -> PlanFact {
        let fact = |value: String, small: Option<String>| PlanFact {
            name: "Cost".to_owned(),
            value,
            small,
            changed: false,
            undo: None,
            evidence: Some(PlanEvidence::Cost),
        };
        let nothing_behind = |value: &str, small: Option<&str>| PlanFact {
            evidence: None,
            ..fact(value.to_owned(), small.map(str::to_owned))
        };
        let cost = self.cost_of(self.of.plan);
        let planned = cost.says();
        let was = self.of.before.filter(|_| self.is_a_proposal());
        let was = was.and_then(|before| self.cost_of(before.plan).says());
        let was = was.filter(|was| Some(was) != planned.as_ref());
        // What the round before said takes the place of what it is made of.
        let known = |value: String, small: Option<String>| match was {
            Some(was) => PlanFact {
                changed: true,
                ..fact(value, Some(format!("was {was}")))
            },
            None => fact(value, small),
        };
        let spent = self.progress();
        let spent = spent.and_then(|progress| progress.spent.as_ref());
        match (cost, planned) {
            (Cost::Nothing, _) => nothing_behind("Nothing it names", None),
            (Cost::Hidden, _) => nothing_behind("Not shown", Some("on this machine")),
            (Cost::Paid { .. }, value) => {
                let says: Vec<String> = [self.budget_says(), self.agents_say()]
                    .into_iter()
                    .flatten()
                    .collect();
                let says = (!says.is_empty()).then(|| says.join(", "));
                known(value.unwrap_or_default(), says)
            }
            (Cost::Work(_) | Cost::Unknown(_), planned) if self.is_over() || spent.is_some() => {
                let without_price = spent.and_then(|spent| spent.aside.clone());
                let small = match (planned, spent) {
                    // The guess is in dollars, and this has all or a part of it in tokens.
                    _ if without_price.is_some() => without_price,
                    (Some(planned), _) if self.is_over() => Some(format!("planned {planned}")),
                    (Some(planned), _) => Some(format!("of {planned}")),
                    (None, None) => Some("its price was not reported".to_owned()),
                    (None, Some(_)) => None,
                };
                let spent = spent.map(|spent| spent.amount.clone());
                fact(spent.unwrap_or_else(|| "not known".to_owned()), small)
            }
            (Cost::Work(_), value) => known(value.unwrap_or_default(), Some(self.work_says())),
            (Cost::Unknown(why), _) => {
                let limit = self.limit_says().map(|limit| format!("{why}, {limit}"));
                nothing_behind("not known yet", Some(limit.as_deref().unwrap_or(why)))
            }
        }
    }

    /// What a plan costs before anybody works on it. One that buys nothing says nothing yet of what
    /// its agents cost.
    pub(super) fn cost_of<'p>(&self, plan: &'p PlanDocument) -> Cost<'p> {
        let work = self.work_of(plan);
        let budget = plan.money.as_ref();
        let is_it =
            |budget: &&Budget| budget.total.hundredths() != 0 || matches!(work, Cost::Nothing);
        match budget.filter(is_it) {
            Some(budget) => Cost::Paid {
                sign: &budget.currency,
                amount: everybody(budget.total, budget.people),
            },
            None => work,
        }
    }

    /// What the agents cost who build a plan, whatever it buys.
    fn work_of(&self, plan: &PlanDocument) -> Cost<'static> {
        // Zero is what an author writes who has nothing to guess.
        let said = plan.work_cost.filter(|cost| cost.hundredths() > 0);
        if said.is_none() && !plan.steps.iter().any(PlanStep::is_built) {
            return Cost::Nothing;
        }
        if self.of.prices == Prices::Hidden {
            return Cost::Hidden;
        }
        let known = self.forecast_for(plan);
        let cost = known.and_then(|forecast| forecast.cost(self.of.said(plan)));
        match cost.map(|cost| cost.whole()).or(said.map(in_dollars)) {
            Some(amount) => Cost::Work(amount),
            None if plan.starts.is_some() => Cost::Unknown("its author did not say"),
            None if known.is_some() => Cost::Unknown("past runs have no price"),
            None => Cost::Unknown("too few past runs"),
        }
    }

    /// `$412 each, at most $4,000, then $64 more a month`. `None` for a total and no more.
    fn budget_says(&self) -> Option<String> {
        let budget = self.of.plan.money.as_ref()?;
        let sign = budget.currency.as_str();
        let each = budget.people;
        let each = each.map(|_| format!("{} each", money(sign, budget.total)));
        let at_most = budget.at_most;
        let at_most = at_most.map(|most| format!("at most {}", money(sign, most)));
        let after = budget.after.as_ref().map(|after| format!("then {after}"));
        let says: Vec<String> = each.into_iter().chain(at_most).chain(after).collect();
        (!says.is_empty()).then(|| says.join(", "))
    }

    /// `about $12 for the agents`, for a plan that buys something: that is paid apart. `None` when
    /// nobody can say it.
    pub(super) fn agents_say(&self) -> Option<String> {
        let spent = self.progress();
        let spent = spent.and_then(|progress| progress.spent.as_ref());
        let spent = spent.map(|spent| spent.amount.clone());
        let amount = spent.or_else(|| self.work_of(self.of.plan).says())?;
        Some(format!("{amount} for the agents"))
    }

    /// `the limit is $5`, `the limit is 40M tokens`, `the limit is $5 or 40M tokens`: whichever the
    /// run reaches first. `None` when nothing limits it.
    fn limit_says(&self) -> Option<String> {
        let most = Measure::ALL.into_iter().filter_map(|measure| {
            let most = measure.write(self.of.limit.of(measure)?);
            Some(match measure {
                Measure::Cost => most,
                Measure::Tokens => format!("{most} tokens"),
            })
        });
        let most = most.collect::<Vec<_>>().join(" or ");
        (!most.is_empty()).then(|| format!("the limit is {most}"))
    }

    /// Where the cost of the agents' work comes from, and the most the run may use.
    fn work_says(&self) -> String {
        let limit = self.limit_says();
        let plan = self.of.plan;
        let forecast = self.forecast_for(plan);
        let known = forecast
            .and_then(|it| it.cost(self.of.said(plan)))
            .is_some();
        match (known, limit) {
            (true, Some(limit)) => limit,
            (true, None) => "to build, from past runs".to_owned(),
            (false, Some(limit)) => format!("estimated, {limit}"),
            (false, None) => "estimated".to_owned(),
        }
    }

    /// How much dearer than `was` the plan is. `None` when a reader sees the same cost, or when one
    /// of the two has none.
    pub(super) fn cost_moved(&self, was: &PlanDocument) -> Option<CostMoved> {
        let by = |sign: &str, was: Amount, now: Amount| {
            let more = now.hundredths().checked_sub(was.hundredths())?;
            let size = Amount::from_hundredths(more.checked_abs()?);
            (more != 0).then(|| CostMoved::By {
                size: money(sign, size),
                more: more > 0,
            })
        };
        let (was, now) = (self.cost_of(was), self.cost_of(self.of.plan));
        match (&was, &now) {
            (
                Cost::Paid { sign, amount: was },
                Cost::Paid {
                    sign: same,
                    amount: now,
                },
            ) if sign == same => by(sign, *was, *now),
            // As they are read: what is taken away is two rounded numbers.
            (Cost::Work(was), Cost::Work(now)) => by(DOLLAR, rough(*was), rough(*now)),
            _ => Some(CostMoved::Another(format!(
                "{}, not {}",
                now.says()?,
                was.says()?
            ))),
        }
    }

    pub(super) fn touches(&self) -> PlanFact {
        let touched = self.of.plan.outside.iter().filter(|outside| {
            let left_out = |step| self.left_out.contains(step);
            let nobody = !outside.steps.is_empty() && outside.steps.iter().all(left_out);
            outside.touch != Touch::Reads && !nobody
        });
        let mut groups: Vec<(&str, usize)> = Vec::new();
        for (unit, count) in touched
            .clone()
            .filter_map(|it| Some((it.unit.as_deref()?, it.count)))
        {
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            match groups.iter_mut().find(|(known, _)| *known == unit) {
                Some((_, sum)) => *sum = sum.saturating_add(count),
                None => groups.push((unit, count)),
            }
        }
        groups.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let groups = groups
            .iter()
            .map(|(unit, count)| counted(*count, unit, &plural(unit)));
        let groups: Vec<String> = groups.collect();
        let (value, small) = match (groups.split_first(), self.files_touched()) {
            (None, Some(files)) => (files.count, files.note),
            // Nothing of it is counted, so the first one says its own name.
            (None, None) => match touched.clone().next() {
                Some(only) => (only.what.clone(), Some(self.clause(&only.note))),
                None if self.is_over() => ("Nothing".to_owned(), None),
                None => ("Nothing it names".to_owned(), None),
            },
            (Some((first, [])), None) => {
                let largest = touched.max_by_key(|it| it.count);
                (first.clone(), largest.map(|it| self.clause(&it.note)))
            }
            (Some((first, rest)), files) => {
                let files = files.map(|files| files.among);
                let rest: Vec<String> = rest.iter().cloned().chain(files).collect();
                let small = match rest.as_slice() {
                    [one] => format!("and {one}"),
                    many => enumeration(many, "and"),
                };
                (first.clone(), Some(small))
            }
        };
        PlanFact {
            name: "Touches".to_owned(),
            value,
            small,
            changed: false,
            undo: None,
            evidence: Some(PlanEvidence::Touches),
        }
    }

    /// The files the run changed, once it is over, or the ones the plan names. For a plan that
    /// names none, the places its steps may write in.
    fn files_touched(&self) -> Option<Files> {
        let changed = self.progress().and_then(|progress| progress.files);
        if let Some(changed) = changed.filter(|_| self.is_over()) {
            let count = counted(changed, "file", "files");
            let more = self.files_not_in_the_plan();
            let more = u64::try_from(more).unwrap_or(u64::MAX);
            let more = (more > 0).then(|| format!("{} not in the plan", grouped(more)));
            return (changed > 0).then(|| Files {
                among: match &more {
                    Some(more) => format!("{count}, {more}"),
                    None => count.clone(),
                },
                note: more,
                count,
            });
        }
        let steps = self.of.plan.steps.iter();
        let steps = steps.filter(|step| !self.left_out.contains(&step.id));
        let files: BTreeSet<String> = steps
            .clone()
            .flat_map(|step| self.of.files_of(step))
            .collect();
        if files.is_empty() {
            let places: BTreeSet<&String> = steps.flat_map(|step| &step.scope).collect();
            let note = "where its steps may write";
            let count = counted(places.len(), "place", "places");
            return (!places.is_empty()).then(|| Files {
                among: format!("{count} {note}"),
                note: Some(note.to_owned()),
                count,
            });
        }
        let tested = steps
            .into_iter()
            .any(|step| !self.of.proof_files(step).is_empty());
        let count = counted(files.len(), "file", "files");
        Some(Files {
            among: count.clone(),
            note: tested.then(|| {
                let whose = if files.len() == 1 { "its" } else { "their" };
                format!("and {whose} tests")
            }),
            count,
        })
    }

    pub(super) fn undo(&self) -> PlanFact {
        let fact = |undo: UndoLook, value: String, small: Option<String>| PlanFact {
            name: "Undo".to_owned(),
            value,
            small,
            changed: false,
            undo: Some(undo),
            evidence: None,
        };
        let plan = self.of.plan;
        let way_back = plan.way_back.as_ref().map(|way| self.clause(way));
        let steps = plan.steps.iter().filter(|step| !step.undo.is_free());
        let mut steps: Vec<&PlanStep> = steps
            .filter(|step| !self.left_out.contains(&step.id))
            .collect();
        let from = |step: &&PlanStep| self.line.schedule.slot(&step.id).map(|slot| slot.from);
        steps.sort_by_key(from);
        let progress = self.progress();
        let began = |step: &&&PlanStep| progress.is_some_and(|it| it.has_begun(&step.id));
        // Past it, the worst that began is what is true now.
        let begun = steps.iter().filter(began).map(|step| &step.undo);
        let worst = begun.max_by_key(|undo| matches!(undo, Undo::Never(_)));
        match worst {
            Some(Undo::Never(why)) => {
                let why = self.clause(why);
                return fact(UndoLook::Never, "No way back".to_owned(), Some(why));
            }
            Some(Undo::Costs(costs)) => {
                let costs = self.clause(costs);
                return fact(UndoLook::Until, "At a cost".to_owned(), Some(costs));
            }
            Some(Undo::Free) | None => {}
        }
        let over = self.is_over();
        let Some(step) = steps.first().filter(|_| !over) else {
            if let Some(delivered) = progress.and_then(|it| it.delivered.clone()) {
                let all = "Revert one change".to_owned();
                return fact(UndoLook::Free, all, Some(delivered));
            }
            // The branch holds all the agents did. It holds nothing of what a person did or
            // decided, nor of a step that can leave no way back, so the author's words stand.
            let beyond = |step: &PlanStep| {
                !step.is_built() || !step.undo.is_free() || step.ask_first.is_some()
            };
            let ships = self.of.ahead.and_then(|ahead| ahead.asks.as_ref());
            let ships = ships.filter(|asks| asks.ships);
            let small = match (over, ships) {
                (true, _) if plan.steps.iter().any(beyond) => way_back,
                (true, _) => Some("nothing has left the branch".to_owned()),
                (false, Some(asks)) => {
                    let ships = match asks.who.as_str() {
                        "You" => "until you ship",
                        _ => "until it ships",
                    };
                    way_back.or_else(|| Some(ships.to_owned()))
                }
                (false, None) => way_back,
            };
            return fact(UndoLook::Free, "All of it".to_owned(), small);
        };
        let until = self.deadline(step);
        let until = until.unwrap_or_else(|| format!("step {}", self.number(&step.id)));
        match &step.undo {
            Undo::Costs(costs) => {
                let then = format!("then {}", self.clause(costs));
                fact(UndoLook::Until, format!("Free until {until}"), Some(then))
            }
            Undo::Never(why) => {
                let dated = self.dated_question(step).is_some();
                let small = way_back.filter(|_| !dated);
                let small = small.unwrap_or_else(|| self.clause(why));
                fact(UndoLook::Until, format!("Until {until}"), Some(small))
            }
            Undo::Free => fact(UndoLook::Free, "All of it".to_owned(), None),
        }
    }

    /// The day somebody has to say yes to `step`, when its question has one.
    fn deadline(&self, step: &PlanStep) -> Option<String> {
        let on = self.dated_question(step)?;
        let first = self.of.plan.starts?;
        Some(match self.line.scale {
            Scale::Week => weekday(on),
            _ => whole_day(on, first.year()),
        })
    }

    /// The day of the question that protects `step`: its own, or the one of the step that already
    /// left no way back before it.
    fn dated_question(&self, step: &PlanStep) -> Option<jiff::civil::Date> {
        let own = self.asked_on(step);
        own.or_else(|| {
            let mut before = self.of.plan.waits_for(step).into_iter();
            before.find_map(|id| {
                let before = self.of.plan.step(id)?;
                let asked = (!before.undo.is_free()).then_some(before)?;
                self.asked_on(asked)
            })
        })
    }

    /// How one step goes back, for whoever opened it.
    pub(super) fn undo_of(&self, step: &PlanStep) -> (UndoLook, String) {
        match &step.undo {
            Undo::Free => (UndoLook::Free, "Can be undone".to_owned()),
            Undo::Costs(costs) => (UndoLook::Until, format!("Going back has a cost: {costs}")),
            Undo::Never(why) => (
                UndoLook::Never,
                format!("No way back after this step: {why}"),
            ),
        }
    }
}

/// An amount for each person, for all of them.
pub(super) fn everybody(amount: Amount, people: Option<u32>) -> Amount {
    let people = i64::from(people.unwrap_or(1));
    Amount::from_hundredths(amount.hundredths().saturating_mul(people))
}

/// What the agents' work costs, as finely as a person would guess it.
pub(super) fn dollars(cost: Usd) -> String {
    money(DOLLAR, rough(cost))
}

/// What an author guesses that the agents' work costs, which a plan writes in dollars.
fn in_dollars(guess: Amount) -> Usd {
    let cents = u64::try_from(guess.hundredths()).unwrap_or(0);
    Usd::from_micros(cents.saturating_mul(Usd::CENT.micros()))
}
