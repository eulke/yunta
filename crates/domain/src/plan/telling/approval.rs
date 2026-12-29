//! What a yes to the plan starts, how far the run goes by itself from there, and the other ways it
//! can go.
//!
//! The steps come from [`UntilAsked`], which plays the plan by the same rules the loop builds it
//! by. How far it goes comes from the [`Leeway`] of the step that builds it, which is the one the
//! loop asks. So neither line can say something the run does not do.

use std::collections::BTreeSet;

use super::super::approval::{HowFar, LeewayOption, PlanApproval};
use super::super::figures::sentence;
use super::super::work::UntilAsked;
use super::{enumeration, Asks, Telling};
use crate::breakdown::counted;
use crate::id::{OptionId, TaskId};
use crate::outside_plan::{Choice, Leeway, OutsidePlan};

const TITLE: &str = "Only for this plan";

/// What [`Choice::GoOn`] says in a run that asks nobody between the plan and its delivery.
const SEEN_WHEN_DONE: &str = "You see it on the step, and again when it is done. Changes to \
     existing tests come first.";

impl Telling<'_> {
    /// What whoever answers reads and picks. `leeway` is the one of the step that goes by the plan,
    /// `asks` the first time the run needs a person after it, and `yes` the answers that approve it.
    #[must_use]
    pub fn approval(
        &self,
        leeway: &Leeway,
        asks: Option<&Asks>,
        yes: Vec<OptionId>,
    ) -> PlanApproval {
        let until = UntilAsked::of(self.plan);
        let others = self.plan.steps.iter().zip(1..);
        let others = others.filter(|(step, _)| !step.is_built());
        let others = others.map(|(_, number)| number);
        let again = Again {
            stops: self.numbers(&until.asks),
            others: others.collect(),
            asks,
        };
        let in_force = leeway.as_one();
        let told = in_force.choice();
        let options = Choice::ALL.into_iter().filter_map(|choice| {
            let value = match choice {
                _ if choice == told => in_force.clone(),
                Choice::GoOn => OutsidePlan::GoOn,
                Choice::AskSome => OutsidePlan::AskSome(leeway.cases()?),
                Choice::Ask => OutsidePlan::Ask {
                    go_on_in: Vec::new(),
                },
                Choice::Never => OutsidePlan::Never,
            };
            Some(LeewayOption {
                choice,
                name: choice.label().to_owned(),
                says: match (&value, asks) {
                    (OutsidePlan::GoOn, None) => SEEN_WHEN_DONE.to_owned(),
                    _ => value.says(),
                },
                in_force: choice == told,
                how_far: again.after(&value, choice != told),
                blocked: leeway.refusal(&value),
                value,
            })
        });
        PlanApproval {
            starts: self.starts(&until),
            how_far: again.after(&in_force, false),
            added: None,
            yes,
            title: TITLE.to_owned(),
            options: options.collect(),
            floors: leeway.floors(),
        }
    }

    /// The first line. A plan that asks nothing on its way changes all it names. Any other says
    /// which steps go before its first question.
    fn starts(&self, until: &UntilAsked) -> String {
        let steps = self.plan.steps.iter();
        let files: BTreeSet<String> = steps.flat_map(|step| self.files_of(step)).collect();
        let first = if until.asks.is_empty() && !files.is_empty() {
            format!(
                "Changes {} on a branch.",
                counted(files.len(), "file", "files")
            )
        } else {
            match self.numbers(&until.begins).as_slice() {
                [] => "Starts no step yet.".to_owned(),
                [only] => format!("Starts step {only}."),
                steps => format!("Starts steps {}.", in_a_row(steps)),
            }
        };
        let meanwhile = self.plan.meanwhile.as_deref().map(sentence);
        let said: Vec<String> = [first].into_iter().chain(meanwhile).collect();
        said.join(" ")
    }

    fn numbers(&self, steps: &[TaskId]) -> Vec<usize> {
        let numbers = steps.iter().filter_map(|step| self.plan.number(step));
        numbers.collect()
    }
}

/// `1 and 2`, `1 to 4`, `1, 3 and 4`.
fn in_a_row(steps: &[usize]) -> String {
    match steps {
        [first, .., last] if steps.len() > 2 && last - first + 1 == steps.len() => {
            format!("{first} to {last}")
        }
        _ => {
            let steps: Vec<String> = steps.iter().map(ToString::to_string).collect();
            enumeration(&steps, "and")
        }
    }
}

/// When the run asks after the yes, whatever a step may do outside the plan.
struct Again<'a> {
    /// The numbers of the steps the plan asks about, in the order of the questions.
    stops: Vec<usize>,
    /// The numbers of the steps that no agent of the run does. Each one is done when a person says
    /// so, and the run asks.
    others: Vec<usize>,
    asks: Option<&'a Asks>,
}

impl Again<'_> {
    /// The second line, with `value` in force.
    fn after(&self, value: &OutsidePlan, only_here: bool) -> HowFar {
        let asks_first = matches!(value, OutsidePlan::Ask { .. });
        let (before, opens) = match value {
            OutsidePlan::GoOn => ("It works ", "on its own".to_owned()),
            OutsidePlan::AskSome(cases) => {
                let places = in_places(cases.ask_in().len());
                let past = cases.most_files().map(|most| format!("past {most}"));
                let cases: Vec<String> = places.into_iter().chain(past).collect();
                let opens = format!(
                    "on its own, and asks you first {}",
                    enumeration(&cases, "or")
                );
                ("It works ", opens)
            }
            OutsidePlan::Ask { go_on_in } => {
                let except = in_places(go_on_in.len()).map(|places| format!(" (except {places})"));
                let opens = format!(
                    "asks you before it goes outside the plan{}",
                    except.unwrap_or_default()
                );
                ("It ", opens)
            }
            OutsidePlan::Never => ("It works ", "on its own, inside the plan".to_owned()),
        };
        HowFar {
            before: before.to_owned(),
            opens,
            after: if asks_first {
                self.asks_too() + &self.asks_if_done()
            } else {
                self.asks_again() + &self.asks_if_done()
            },
            only_here: only_here.then(|| format!(" {TITLE}.")),
        }
    }

    /// For a line that says the run works on its own: a sentence of its own says when it asks.
    fn asks_again(&self) -> String {
        let (gate, anothers) = self.gate();
        let mut moments = self.stops();
        moments.extend(gate);
        let when = enumeration(&moments, "and");
        let again = match (moments.is_empty(), self.stops.is_empty()) {
            (true, _) if anothers.is_some() => String::new(),
            (true, _) => " It asks you again if it gets stuck.".to_owned(),
            (false, true) => format!(" It asks you again {when}, or if it gets stuck."),
            (false, false) => format!(" It asks you again {when}."),
        };
        format!(".{again}{}", anothers.unwrap_or_default())
    }

    /// For a line that already says that it asks: these are more of its moments.
    fn asks_too(&self) -> String {
        let (gate, anothers) = self.gate();
        let mut moments = self.stops();
        moments.extend(gate);
        let when = enumeration(&moments, "and");
        let stuck = self.stops.is_empty() && anothers.is_none();
        let too = match (moments.len(), stuck) {
            (0, false) => String::new(),
            (0, true) => ", and if it gets stuck".to_owned(),
            (_, true) => format!(", {when}, and if it gets stuck"),
            (1, false) => format!(", and {when}"),
            (_, false) => format!(", {when}"),
        };
        format!("{too}.{}", anothers.unwrap_or_default())
    }

    fn asks_if_done(&self) -> String {
        match self.others.as_slice() {
            [] => String::new(),
            [only] => format!(" It also asks you if step {only} is done."),
            steps => format!(" It also asks you if steps {} are done.", in_a_row(steps)),
        }
    }

    fn stops(&self) -> Vec<String> {
        let stops = self.stops.iter();
        stops.map(|step| format!("before step {step}")).collect()
    }

    /// When the first gate after the plan asks whoever reads the line, or the sentence of one that
    /// asks the approvers its workflow names.
    fn gate(&self) -> (Option<String>, Option<String>) {
        let Some(asks) = self.asks else {
            return (None, None);
        };
        let when = if asks.ships {
            "before it ships"
        } else {
            &asks.why
        };
        if asks.who == "You" {
            return (Some(when.to_owned()), None);
        }
        let stuck = if self.stops.is_empty() {
            ", or you if it gets stuck"
        } else {
            ""
        };
        let anothers = format!(" It asks an approver {when}{stuck}.");
        (None, Some(anothers))
    }
}

/// `in 1 place`, `in 2 places`. `None` for none.
fn in_places(count: usize) -> Option<String> {
    (count > 0).then(|| format!("in {}", counted(count, "place", "places")))
}

#[cfg(test)]
mod tests;
