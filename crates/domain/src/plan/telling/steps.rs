//! The steps of a plan in their order, each with its place in time.
//!
//! A row says in words what its lane draws, because a narrow screen shows no lanes and a reader who
//! cannot see them reads the same. The questions of a person and the point of no return have rows
//! of their own, right where they happen.

use std::collections::BTreeMap;

use jiff::civil::Date;

use super::super::card::{
    LaneBar, LaneKey, LaneMark, PlanStepState, StepLine, StepRow, StepsView, UndoLook,
};
use super::super::figures::{
    day_after, days, late, length, nth, short_weekday, to_spare, weekday, weekday_and_day, Scale,
};
use super::super::schedule::{moment, Slot, Stretch};
use super::super::{AskFirst, PlanPlace, PlanStep, Undo};
use super::asking::order;
use super::{enumeration, retitled, small, Ahead, Asks, StepProgress, Teller, Worked};
use crate::document::Part;
use crate::event::DecisionKind;
use crate::id::{TaskId, SECS_PER_DAY};
use crate::mark::Answerer;

impl Teller<'_> {
    pub(super) fn steps(&self) -> StepsView {
        let plan = self.of.plan;
        let slots: BTreeMap<&TaskId, &Slot> = (self.line.schedule.steps.iter())
            .map(|slot| (&slot.step, slot))
            .collect();
        // The lane of a single step says nothing its own line does not.
        let lanes = plan.steps.len() > 1 && self.times_are_known();
        let mut rows = Vec::new();
        let mut phase = None;
        let (mut costs, mut never) = (false, false);
        for step in &plan.steps {
            if step.phase.is_some() && step.phase != phase {
                phase.clone_from(&step.phase);
                rows.extend(step.phase.clone().map(|name| StepRow::Phase { name }));
            }
            let slot = slots.get(&step.id).copied();
            if self.nobody_does(&step.id) {
                // Nobody answers for it any more, and it takes no way back with it.
                rows.push(StepRow::Step(self.step(step, None)));
                continue;
            }
            if let Some(ask) = &step.ask_first {
                rows.push(self.question(step, ask, slot));
            }
            match &step.undo {
                Undo::Costs(why) if !costs && !never => {
                    costs = true;
                    let why = self.clause(why);
                    rows.push(StepRow::Line {
                        says: format!("From here, {why}"),
                        undo: UndoLook::Until,
                    });
                }
                Undo::Never(_) if !never => {
                    never = true;
                    rows.push(StepRow::Line {
                        says: "No way back from here".to_owned(),
                        undo: UndoLook::Never,
                    });
                }
                Undo::Free | Undo::Costs(_) | Undo::Never(_) => {}
            }
            rows.push(StepRow::Step(self.step(step, slot)));
        }
        if let Some(ahead) = self.of.ahead.filter(|_| !self.stopped()) {
            rows.extend(self.goes_on_to(ahead));
            rows.extend(ahead.asks.as_ref().map(|asks| self.asks(asks)));
        }
        if !lanes {
            for row in &mut rows {
                match row {
                    StepRow::Step(StepLine { bars, .. })
                    | StepRow::Person { bars, .. }
                    | StepRow::After { bars, .. } => bars.clear(),
                    StepRow::Phase { .. } | StepRow::Line { .. } => {}
                }
            }
        }
        StepsView {
            key: self.key(&rows),
            ticks: match lanes {
                true => self.line.ticks(plan.starts),
                false => Vec::new(),
            },
            now: self.line.now().filter(|_| lanes),
            rows,
        }
    }

    fn step(&self, step: &PlanStep, slot: Option<&Slot>) -> StepLine {
        let state = self.state_of(&step.id);
        let crew = self.of.crew(self.of.pace());
        let spare = match self.is_a_proposal() {
            true => self.line.schedule.spare(self.of.plan, crew, &step.id),
            false => 0,
        };
        let has_room = to_spare(spare, self.line.scale);
        let word = || Some(self.answerer(&step.id).word_of(&state).to_owned());
        let stands = match state {
            PlanStepState::Proposed | PlanStepState::Done => None,
            PlanStepState::Pending => word().filter(|_| self.stopped()),
            PlanStepState::Running
            | PlanStepState::Waiting { .. }
            | PlanStepState::Stopped
            | PlanStepState::Failed => word(),
            PlanStepState::LeftOut => self.left_out_says(&step.id),
        };
        let after = match state {
            PlanStepState::LeftOut => Vec::new(),
            _ => self.after(step),
        };
        let again = self.failed_tries(&step.id).len();
        let again = (again > 0).then(|| format!("{} try", nth(again + 1)));
        let says = step.who.iter().cloned();
        let room = has_room.as_ref().map(|_| spare);
        let says = says.chain(after).chain(has_room).chain(again);
        let moved = self
            .moved
            .steps
            .get(&step.id)
            .filter(|_| self.is_a_proposal());
        let files = self.of.files_of(step);
        StepLine {
            step: self.step_ref(&step.id).unwrap_or_else(|| no_number(step)),
            place: PlanPlace::from(Part::Step {
                step: step.id.clone(),
            }),
            title: retitled(step, moved),
            state,
            files: match files.is_empty() && step.is_built() {
                true => step.scope.clone(),
                false => files,
            },
            says: says.chain(stands).collect(),
            when: self.when(step, slot),
            also: self.also_lines(&step.id, state),
            bars: slot.map_or_else(Vec::new, |slot| self.bars(slot, state, room)),
        }
    }

    /// Who must answer what a step waits for.
    fn answerer(&self, step: &TaskId) -> Answerer {
        let progress = self.progress_of(step);
        progress.map_or(Answerer::Unknown, |step| step.answerer)
    }

    /// How a step goes. What a run that ended was still at was cut, so no step of it is at work.
    pub(super) fn state_of(&self, step: &TaskId) -> PlanStepState {
        let Some(progress) = self.progress() else {
            return PlanStepState::Proposed;
        };
        if self.left_out.contains(step) {
            return PlanStepState::LeftOut;
        }
        let state = progress.steps.get(step).map(|step| step.state);
        match state.unwrap_or(PlanStepState::Pending) {
            state if progress.over && state.is_under_way() => match progress.has_begun(step) {
                true => PlanStepState::Stopped,
                false => PlanStepState::Pending,
            },
            // Nobody is asked by a run that is over.
            PlanStepState::Waiting { .. } if progress.over => PlanStepState::Failed,
            state => state,
        }
    }

    /// Whether every step that began has a moment. An agent that plans for itself does its steps in
    /// one go, and nothing says when it passes from one to the next.
    fn times_are_known(&self) -> bool {
        let unseen = |step: &StepProgress| step.worked == Worked::Unseen;
        self.progress()
            .is_none_or(|progress| !progress.steps.values().any(unseen))
    }

    /// Whether a person left the step out, or the run ended before it began.
    fn nobody_does(&self, step: &TaskId) -> bool {
        let ended = self.progress().filter(|_| self.stopped());
        self.left_out.contains(step) || ended.is_some_and(|progress| !progress.has_begun(step))
    }

    /// The times somebody tried a step before the last one.
    fn failed_tries(&self, step: &TaskId) -> &[Stretch] {
        match self.progress_of(step).map(|step| &step.worked) {
            Some(Worked::At(began)) => &began.failed,
            Some(Worked::NotYet | Worked::Unseen) | None => &[],
        }
    }

    /// Where the last try of a step is, or the only one it will have.
    fn last_try(&self, step: &TaskId, slot: &Slot) -> Stretch {
        let from = match self.progress_of(step).map(|step| &step.worked) {
            Some(Worked::At(began)) => began.at,
            Some(Worked::NotYet | Worked::Unseen) | None => slot.from,
        };
        Stretch { from, to: slot.to }
    }

    /// When a step happens, for a plan told in days, or how long it takes, for a shorter one.
    /// `None` for one that is over at a moment nobody knows, and for one nobody does.
    pub(super) fn when(&self, step: &PlanStep, slot: Option<&Slot>) -> Option<String> {
        let progress = self.progress_of(&step.id);
        let over = progress.filter(|step| step.state != PlanStepState::Running);
        let unseen = over.is_some_and(|step| step.worked == Worked::Unseen);
        (!unseen && !self.nobody_does(&step.id)).then(|| self.expected(step, slot))
    }

    fn expected(&self, step: &PlanStep, slot: Option<&Slot>) -> String {
        let Some(slot) = slot else {
            return length(step.takes.as_secs());
        };
        let first = slot.from / SECS_PER_DAY;
        // What ends at midnight ended the day before.
        let last = (slot.to.saturating_sub(1) / SECS_PER_DAY).max(first);
        match (self.line.scale, self.of.plan.starts) {
            (Scale::Minutes | Scale::Hours, _) | (Scale::Week | Scale::Dates, None) => {
                let tries = self.failed_tries(&step.id).iter().copied();
                let tries = tries.chain([self.last_try(&step.id, slot)]);
                length(tries.map(|it| it.to.saturating_sub(it.from)).sum())
            }
            (Scale::Days, _) if first == last => format!("day {}", first + 1),
            (Scale::Days, _) => format!("days {} to {}", first + 1, last + 1),
            (Scale::Week, Some(starts)) => {
                let name = |day| short_weekday(day_after(starts, day));
                match first == last {
                    true => name(first),
                    false => format!("{} to {}", name(first), name(last)),
                }
            }
            (Scale::Dates, Some(starts)) => days(
                day_after(starts, first),
                day_after(starts, last),
                starts.year(),
            ),
        }
    }

    fn bars(&self, slot: &Slot, state: PlanStepState, room: Option<u64>) -> Vec<LaneBar> {
        let now = self.progress().map_or(0, |progress| progress.now);
        let bar = |from: u64, to: u64, mark: LaneMark| LaneBar {
            from: self.line.at(from),
            to: self.line.at(to),
            mark,
        };
        let Stretch { from, to } = self.last_try(&slot.step, slot);
        let last = match state {
            PlanStepState::Proposed => match room {
                None => vec![bar(from, to, LaneMark::Sets)],
                Some(room) => vec![
                    bar(from, to, LaneMark::Loose),
                    bar(to, to.saturating_add(room), LaneMark::Spare),
                ],
            },
            PlanStepState::Stopped => vec![bar(from, to, LaneMark::Stopped)],
            PlanStepState::Pending => vec![bar(from, to, LaneMark::Left)],
            PlanStepState::Running => vec![bar(from, to, LaneMark::Working)],
            PlanStepState::Failed
            | PlanStepState::Waiting {
                on: DecisionKind::Failure,
            } => vec![bar(from, to, LaneMark::Failed)],
            PlanStepState::Waiting { .. } => {
                let until = now.clamp(from, to.max(from));
                vec![
                    bar(from, until, LaneMark::Held),
                    bar(until, to, LaneMark::Left),
                ]
            }
            PlanStepState::Done => vec![bar(from, to, LaneMark::Done)],
            PlanStepState::LeftOut => Vec::new(),
        };
        // One that has not worked at all yet, or has nothing left, draws no such stretch.
        let nothing = |bar: &LaneBar| {
            bar.from == bar.to && matches!(bar.mark, LaneMark::Held | LaneMark::Left)
        };
        let last = last.into_iter().filter(|bar| !nothing(bar));
        let failed = self.failed_tries(&slot.step).iter();
        let failed = failed.map(|it| bar(it.from, it.to, LaneMark::Failed));
        failed.chain(last).collect()
    }

    /// The day a question is asked, when it has one: its author's, or a later one when the work
    /// before it ends later.
    pub(super) fn asked_on(&self, step: &PlanStep) -> Option<Date> {
        let on = step.ask_first.as_ref()?.on?;
        let starts = self.of.plan.starts?;
        let slot = self.line.schedule.slot(&step.id);
        let asked = slot.and_then(|slot| slot.asked);
        let day = asked.map(|asked| day_after(starts, asked.at / SECS_PER_DAY));
        Some(day.map_or(on, |day| day.max(on)))
    }

    /// What a person decides before a step.
    fn question(&self, step: &PlanStep, ask: &AskFirst, slot: Option<&Slot>) -> StepRow {
        let progress = self.progress_of(&step.id);
        let past = progress.is_some_and(|step| step.worked != Worked::NotYet);
        let asked = slot.and_then(|slot| slot.asked);
        let bar = |from: u64, to: u64, mark: LaneMark| LaneBar {
            from: self.line.at(from),
            to: self.line.at(to),
            mark,
        };
        let mut bars = Vec::new();
        if let Some(asked) = asked.filter(|_| !past) {
            let wait = ask.wait.map_or(0, |wait| wait.as_secs());
            if wait > 0 {
                let since = asked.since.saturating_sub(wait);
                bars.push(bar(since, asked.since, LaneMark::Wait));
            }
            let free = self.line.schedule.free.as_ref();
            if let Some(free) = free.filter(|free| free.before == step.id) {
                bars.push(bar(free.from, free.until, LaneMark::Spare));
            }
        }
        bars.extend(asked.map(|asked| bar(asked.at, asked.at, LaneMark::You)));
        let plan = self.of.plan;
        let year = plan.starts.map(|starts| starts.year());
        let on = self.asked_on(step);
        let late = on
            .zip(ask.on)
            .and_then(|(on, planned)| late(moment(plan, on).saturating_sub(moment(plan, planned))));
        let on = on.map(|on| match self.line.scale {
            Scale::Week => weekday(on),
            _ => weekday_and_day(on, year.unwrap_or(on.year())),
        });
        let when = ask.when.as_ref();
        let when = when.map(|when| self.clause(when));
        let when = match (on, when) {
            // `Monday at 10`, `Friday 5 March, after six free days`.
            (Some(on), Some(when)) if when.starts_with("at ") => Some(format!("{on} {when}")),
            (Some(on), Some(when)) => Some(format!("{on}, {when}")),
            (on, when) => on.or(when),
        };
        let when = match (when, late) {
            (Some(when), Some(late)) => Some(format!("{when}, {late}")),
            (when, _) => when,
        };
        StepRow::Person {
            who: "You".to_owned(),
            what: small(order(&ask.what)),
            when,
            until: progress.and_then(|step| step.until).filter(|_| !past),
            past,
            bars,
        }
    }

    /// What the workflow does with the plan built.
    fn goes_on_to(&self, ahead: &Ahead) -> Option<StepRow> {
        if ahead.then.is_empty() {
            return None;
        }
        let bars = self.line.after.map(|(from, to)| LaneBar {
            from: self.line.at(from),
            to: self.line.at(to),
            mark: LaneMark::After,
        });
        Some(StepRow::After {
            says: format!("Then {}", enumeration(&ahead.then, "and")),
            bars: bars.into_iter().collect(),
        })
    }

    /// What a person decides with the plan built.
    fn asks(&self, asks: &Asks) -> StepRow {
        let bars = self.line.asked.map(|at| LaneBar {
            from: self.line.at(at),
            to: self.line.at(at),
            mark: LaneMark::You,
        });
        let does = match asks.why.strip_prefix("to ") {
            Some(does) => does.to_owned(),
            None if asks.ships => format!("approve the change {}", asks.why),
            None => format!("decide {}", asks.why),
        };
        StepRow::Person {
            who: asks.who.clone(),
            what: match asks.who.as_str() {
                "You" => does,
                _ => format!("has to {does}"),
            },
            when: None,
            until: None,
            past: self.progress().is_some_and(|progress| progress.answered),
            bars: bars.into_iter().collect(),
        }
    }

    /// What each mark of the lanes says, for the marks that are there.
    fn key(&self, rows: &[StepRow]) -> Vec<LaneKey> {
        let bars = rows.iter().flat_map(|row| match row {
            StepRow::Step(StepLine { bars, .. })
            | StepRow::Person { bars, .. }
            | StepRow::After { bars, .. } => bars.as_slice(),
            StepRow::Phase { .. } | StepRow::Line { .. } => &[],
        });
        let marks: Vec<LaneMark> = bars.map(|bar| bar.mark).collect();
        let has = |mark: LaneMark| marks.contains(&mark);
        let then = self.of.ahead.map_or(&[][..], |ahead| &ahead.then);
        let reviewed = then.iter().any(|step| step.contains("review"));
        let sets = match (has(LaneMark::Loose), self.of.plan.date.is_some()) {
            (false, _) => "when it happens",
            (true, true) => "sets the date",
            (true, false) => "decides when it ends",
        };
        let key = [
            (LaneMark::Sets, sets),
            (LaneMark::Loose, "has time to spare"),
            (LaneMark::Done, "done"),
            (LaneMark::Working, "working now"),
            (LaneMark::Held, "waiting for an answer"),
            (LaneMark::Stopped, "stopped"),
            (LaneMark::Failed, "failed"),
            (LaneMark::Left, "still to do"),
            (LaneMark::Wait, "a wait"),
            (
                LaneMark::After,
                if reviewed { "the review" } else { "after it" },
            ),
            (LaneMark::You, "needs you"),
        ];
        // The dots of the time to spare explain themselves beside the step that has it.
        let spare = has(LaneMark::Spare) && !has(LaneMark::Loose);
        let key = key.into_iter().filter(|(mark, _)| has(*mark));
        let key = key.chain(spare.then_some((LaneMark::Spare, "free days")));
        key.map(|(mark, says)| LaneKey {
            mark,
            says: says.to_owned(),
        })
        .collect()
    }
}

/// A step that is not in its own plan, which no plan has.
pub(super) fn no_number(step: &PlanStep) -> super::StepRef {
    super::StepRef {
        id: step.id.clone(),
        number: 0,
    }
}
