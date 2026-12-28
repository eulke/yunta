//! What a round of a plan moved, for the person whose words it answers.
//!
//! What a person says yes to has a row of its own: a choice, a step, what the plan leaves, the
//! date, the time and the cost. Every other part that moved is a name in one last row, so a round that
//! touches the whole text still begins with what the note asked for.

use jiff::civil::Date;

use super::super::card::{PlanBlock, PlanBlockBody, PlanEvidence, PlanTarget, SinceRow};
use super::super::figures::key_date;
use super::super::rounds::{OutcomeMoved, StepMoved};
use super::super::{PlanDocument, PlanPlace, PlanStep};
use super::facts::CostMoved;
use super::{block, enumeration, Before, Teller};
use crate::document::Part;
use crate::id::TaskId;

/// What moved inside a step is told by its two first differences: with more, it is another step.
const DIFFERENCES: usize = 2;

impl Teller<'_> {
    pub(super) fn since(&self) -> Option<PlanBlock> {
        let before = self.of.before?;
        let mut rows = self.choices_moved(before);
        rows.extend(self.steps_moved(before));
        rows.extend(self.outcomes_moved());
        rows.extend(self.dates_moved(before.plan));
        rows.extend(self.time_and_cost(before.plan));
        rows.extend(self.other_parts(before.plan, rows.is_empty()));
        if rows.is_empty() {
            rows.push(row("Nothing", "the plan is the same".to_owned(), None));
        }
        let round = self.of.round.saturating_sub(1);
        let heading = match &before.notes {
            Some(whose) => format!("What {whose} changed"),
            None => format!("What changed since round {round}"),
        };
        let body = PlanBlockBody::Since { rows };
        Some(block("since", Some(&heading), body))
    }

    fn choices_moved(&self, before: &Before<'_>) -> Vec<SinceRow> {
        let choices = self.of.plan.choices.iter();
        let moved = choices.filter(|choice| self.moved.choices.contains(&choice.id));
        let rows = moved.map(|choice| {
            let taken = &choice.picked.name;
            let asked = before.picks.get(&choice.id);
            // A note can ask for one way and the round take a third one.
            let asked = asked.filter(|pick| pick.option == *taken);
            let says = match asked {
                Some(pick) => format!("{taken}, {} pick", pick.whose),
                None => taken.clone(),
            };
            let id = choice.id.clone();
            row("Choice", says, self.way_to(Part::Choice { id }))
        });
        rows.collect()
    }

    fn steps_moved(&self, before: &Before<'_>) -> Vec<SinceRow> {
        let steps = self.of.plan.steps.iter().filter_map(|step| {
            let says = match self.moved.steps.get(&step.id)? {
                StepMoved::New => format!("new: {}", step.title),
                StepMoved::Changed { title: Some(_) } => step.title.clone(),
                StepMoved::Changed { title: None } => {
                    let was = before.plan.step(&step.id)?;
                    self.differs_in(before.plan, was, step)
                }
            };
            let what = format!("Step {}", self.number(&step.id));
            let step = step.id.clone();
            Some(row(&what, says, self.way_to(Part::Step { step })))
        });
        let gone = self.moved.dropped.iter();
        let gone = gone.map(|step| row("Left out", step.title.clone(), None));
        steps.chain(gone).collect()
    }

    /// What is not the same in a step whose title did not change.
    fn differs_in(&self, before: &PlanDocument, was: &PlanStep, now: &PlanStep) -> String {
        let new = now.changes.iter();
        let new = new.filter(|change| !was.changes.contains(change));
        let gone = was.changes.iter();
        let gone = gone.filter(|change| !now.changes.iter().any(|it| it.at == change.at));
        let change = new.chain(gone).next();
        let moment = was.not_before != now.not_before
            || was.ask_first != now.ask_first
            || self.of.plan.waits_for(now) != before.waits_for(was);
        let differences = [
            (was.does != now.does, "what it does"),
            (was.wording != now.wording, "its text"),
            (was.undo != now.undo, "how it goes back"),
            (was.who != now.who, "who does it"),
            (was.leaves != now.leaves, "what it leaves"),
        ];
        let after = [
            (was.criteria != now.criteria, "how it is proven"),
            (was.takes != now.takes, "how long it takes"),
            (moment, "when it starts"),
            (was.scope != now.scope, "where it may write"),
        ];
        let named = |differences: Vec<(bool, &str)>| {
            let differ = differences.into_iter().filter(|(differs, _)| *differs);
            differ.map(|(_, what)| what.to_owned()).collect::<Vec<_>>()
        };
        let mut all = named(differences.to_vec());
        all.extend(change.map(|change| format!("its change to `{}`", change.at)));
        all.extend(named(after.to_vec()));
        all.truncate(DIFFERENCES);
        match all.as_slice() {
            [] => "what its builder reads".to_owned(),
            told => enumeration(told, "and"),
        }
    }

    fn outcomes_moved(&self) -> Vec<SinceRow> {
        let moved = self.moved.outcomes.iter().filter_map(|(at, moved)| {
            let outcome = self.of.plan.outcomes.get(*at)?;
            let (what, after) = (&outcome.what, &outcome.after);
            let says = match moved {
                OutcomeMoved::New => format!("{what}: {after}"),
                OutcomeMoved::After(was) => format!("{what}: {after}, not {was}"),
                OutcomeMoved::Detail => return None,
            };
            let to = self.link_to(&PlanPlace::item(Part::Outcomes, at + 1)).to;
            Some(row("Today and after", says, Some(to)))
        });
        moved.collect()
    }

    /// `Opens`: `Sat 20 March, not Sat 13 March`.
    fn dates_moved(&self, was: &PlanDocument) -> Vec<SinceRow> {
        let now = self.of.plan;
        let year = |plan: &PlanDocument, day: Date| plan.starts.unwrap_or(day).year();
        let about = |plan: &PlanDocument| {
            let date = plan.date.as_ref()?;
            Some(key_date(date.on, date.until, year(plan, date.on)))
        };
        let starts = |plan: &PlanDocument| {
            let first = plan.starts?;
            Some(key_date(first, None, first.year()))
        };
        let date = now.date.as_ref().or(was.date.as_ref());
        let date = date.map_or("", |date| &date.name);
        let days = [
            (date, about(was), about(now)),
            ("Starts", starts(was), starts(now)),
        ];
        let moved = days.into_iter().filter_map(|(what, was, now)| {
            let says = match (now, was) {
                (Some(now), Some(was)) if now == was => return None,
                (Some(now), Some(was)) => format!("{now}, not {was}"),
                (Some(now), None) => now,
                (None, Some(was)) => format!("no longer on {was}"),
                (None, None) => return None,
            };
            Some(row(what, says, Some(facts())))
        });
        moved.collect()
    }

    /// `Time and cost: 5 min and $0.30 more`, `Time: 5 min less`, `Cost: $0.30 more`.
    fn time_and_cost(&self, was: &PlanDocument) -> Vec<SinceRow> {
        let word = |more: bool| if more { "more" } else { "less" };
        let (by, another) = match self.cost_moved(was) {
            Some(CostMoved::By { size, more }) => (Some((size, more)), None),
            Some(CostMoved::Another(says)) => (None, Some(says)),
            None => (None, None),
        };
        let moved = match (self.longer_than(was), by) {
            (None, None) => None,
            (Some((time, longer)), Some((cost, dearer))) => {
                let same = longer == dearer;
                let time = if same {
                    time
                } else {
                    format!("{time} {}", word(longer))
                };
                Some((
                    "Time and cost",
                    format!("{time} and {cost} {}", word(dearer)),
                ))
            }
            (Some((time, more)), None) => Some(("Time", format!("{time} {}", word(more)))),
            (None, Some((cost, more))) => Some(("Cost", format!("{cost} {}", word(more)))),
        };
        let moved = moved.into_iter().chain(another.map(|says| ("Cost", says)));
        moved
            .map(|(what, says)| row(what, says, Some(facts())))
            .collect()
    }

    /// The parts with no row of their own that are not as they were, by the names a reader gives
    /// them. What its author read does not count: it is not what the plan proposes.
    fn other_parts(&self, was: &PlanDocument, alone: bool) -> Option<SinceRow> {
        let now = self.of.plan;
        let gone = was.outcomes.iter().any(|was| {
            let mut outcomes = now.outcomes.iter();
            !outcomes.any(|outcome| outcome.what == was.what)
        });
        let detail = |moved: &OutcomeMoved| *moved == OutcomeMoved::Detail;
        let outcomes = gone || self.moved.outcomes.values().any(detail);
        // Its rows can move and the total stay, and only then has nobody told it yet.
        let money = was.money != now.money && self.cost_moved(was).is_none();
        let choices = was.choices.iter().any(|was| {
            let now = now.choices.iter().find(|now| now.id == was.id);
            now.is_none_or(|now| now != was && !self.moved.choices.contains(&now.id))
        });
        let way = |part: Part, is_there: bool| {
            let to = is_there.then(|| self.way_to(part));
            to.flatten()
        };
        let touches = PlanTarget::Evidence {
            evidence: PlanEvidence::Touches,
        };
        let parts = [
            (
                was.claim != now.claim,
                "the first sentence",
                way(Part::Claim, true),
            ),
            (
                was.why.reason != now.why.reason,
                "the reason",
                way(Part::Why, true),
            ),
            (
                was.picture != now.picture,
                "the picture",
                way(Part::Picture, now.picture.is_some()),
            ),
            (
                was.look_first != now.look_first,
                "what to look at first",
                way(Part::LookFirst, !now.look_first.is_empty()),
            ),
            (
                outcomes,
                "today and after",
                way(Part::Outcomes, !now.outcomes.is_empty()),
            ),
            (
                was.how != now.how,
                "how it works",
                way(Part::How, now.how.is_some()),
            ),
            (
                order_of(was, now) != order_of(now, was),
                "the order of the steps",
                self.way_to_the_steps(),
            ),
            (money, "the money", way(Part::Money, now.money.is_some())),
            (
                choices,
                "what the choices say",
                way(Part::Choices, !now.choices.is_empty()),
            ),
            (
                was.risks != now.risks,
                "the risks",
                way(Part::Risks, !now.risks.is_empty()),
            ),
            (
                was.limits != now.limits,
                "the limits",
                way(Part::Same, true),
            ),
            (was.outside != now.outside, "what it touches", Some(touches)),
            (
                was.way_back != now.way_back,
                "how it goes back",
                Some(facts()),
            ),
            (
                was.meanwhile != now.meanwhile,
                "what stays true until the next question",
                None,
            ),
            (
                was.shapes != now.shapes,
                "what one step leaves to another",
                None,
            ),
        ];
        let moved = parts.into_iter().filter(|(moved, ..)| *moved);
        let (names, ways): (Vec<_>, Vec<_>) =
            moved.map(|(_, name, way)| (name.to_owned(), way)).unzip();
        if names.is_empty() {
            return None;
        }
        // With several of them there is no one place to go to.
        let to = match <[_; 1]>::try_from(ways) {
            Ok([way]) => way,
            Err(_) => None,
        };
        let what = if alone { "Changed" } else { "Also" };
        Some(row(what, enumeration(&names, "and"), to))
    }

    fn way_to(&self, part: Part) -> Option<PlanTarget> {
        Some(self.link_to(&PlanPlace::from(part)).to)
    }

    fn way_to_the_steps(&self) -> Option<PlanTarget> {
        let step = self.of.plan.steps.first()?.id.clone();
        let block = self.block_of(&Part::Step { step }).to_owned();
        Some(PlanTarget::Block { block, place: None })
    }
}

fn row(what: &str, says: String, to: Option<PlanTarget>) -> SinceRow {
    SinceRow {
        what: what.to_owned(),
        says,
        to,
    }
}

fn facts() -> PlanTarget {
    PlanTarget::Block {
        block: "facts".to_owned(),
        place: None,
    }
}

/// The steps of `plan` that `other` has too, in their order.
fn order_of<'a>(plan: &'a PlanDocument, other: &PlanDocument) -> Vec<&'a TaskId> {
    let ids = plan.steps.iter().map(|step| &step.id);
    ids.filter(|id| other.step(id).is_some()).collect()
}
