//! The one line of time a plan is drawn on: its steps, what comes after them and where a person
//! is needed.

use jiff::civil::Date;

use super::super::card::{Share, Tick};
use super::super::figures::{self, day_after, Scale, DAYS_OF_A_WEEK};
use super::super::schedule::{Lived, Schedule};
use super::{Stands, Telling};
use crate::id::{SECS_PER_DAY, SECS_PER_HOUR, SECS_PER_MINUTE};

/// The marks a line has room for with their names under it.
const TICKS: u64 = 5;
/// How near the present a mark is left out, in shares of the line: its name would run into `now`.
const NEAR_NOW: u16 = 1_200;
/// The least of the line that what went by takes: a twentieth, which is one cell of the narrowest
/// lane of a terminal. With less, a step done in a moment has no room before the present, and
/// reads as still to come.
const LEAST_BEHIND: Share = Share(500);

/// When everything of a plan happens.
pub(super) struct Line {
    pub(super) schedule: Schedule,
    /// The same before anything of it happened.
    pub(super) planned: Schedule,
    pub(super) scale: Scale,
    /// How long it is, in seconds.
    long: u64,
    /// When the workflow works on the plan built. Absent when no run says how long it takes.
    pub(super) after: Option<(u64, u64)>,
    /// When a person is needed after that.
    pub(super) asked: Option<u64>,
    /// Absent before the work starts and once it ended.
    now: Option<u64>,
}

impl Line {
    pub(super) fn of(telling: &Telling<'_>) -> Self {
        let plan = telling.plan;
        let crew = telling.crew(telling.pace());
        let progress = telling.stands.progress();
        let lived = progress.map(|progress| progress.lived(plan));
        let planned = Schedule::at(plan, crew, &Lived::default()).unwrap_or_default();
        let schedule = match &lived {
            Some(lived) => Schedule::at(plan, crew, lived).unwrap_or_default(),
            None => planned.clone(),
        };
        let now = progress.filter(|progress| !progress.over);
        let now = now.map(|progress| progress.now);
        // Late enough, a plan of a few days has two Mondays.
        let days = match plan.starts {
            Some(_) => planned.end.max(schedule.end),
            None => planned.end,
        };
        let mut line = Self {
            scale: Scale::of(days, plan.starts.is_some()),
            long: schedule.end,
            planned,
            schedule,
            after: None,
            asked: None,
            now,
        };
        line.go_on(telling);
        line.long = line.long.max(now.unwrap_or(0)).max(1);
        line
    }

    /// Adds what the run does with the plan built.
    fn go_on(&mut self, telling: &Telling<'_>) {
        /// The person who answers last needs a stretch of the line of their own: a sixth of it.
        const FOR_THE_PERSON: u64 = 6;
        // Nothing comes after a run that ended.
        let stopped = matches!(telling.stands, Stands::Building(progress) if progress.over);
        let Some(ahead) = telling.ahead.filter(|_| !stopped) else {
            return;
        };
        let end = self.schedule.end;
        let usual = telling.forecast.map(|forecast| forecast.after.middle);
        let usual = usual.filter(|usual| *usual > 0);
        let built = match telling.stands {
            Stands::Built(progress) => Some(progress),
            _ => None,
        };
        let asked = built.and_then(|progress| progress.asked);
        if !ahead.then.is_empty() {
            let until = asked.or_else(|| {
                let expected = usual.map(|usual| end.saturating_add(usual));
                let reached = built.map(|progress| progress.now);
                expected.max(reached)
            });
            self.after = until.map(|until| (end, until.max(end)));
        }
        let done = self.after.map_or(end, |(_, until)| until);
        self.long = done;
        if ahead.asks.is_some() {
            self.long = done.saturating_add(done / FOR_THE_PERSON);
            let known = ahead.then.is_empty() || self.after.is_some();
            self.asked = Some(asked.unwrap_or(if known { done } else { self.long }));
        }
    }

    /// Where a moment is on the line, by its time. While what went by is shorter than
    /// [`LEAST_BEHIND`] it takes that much, and what is to come shares the rest.
    pub(super) fn at(&self, seconds: u64) -> Share {
        let by_time = |seconds| Share::of(seconds, self.long);
        let now = self.now.filter(|now| *now > 0);
        let Some(now) = now.filter(|now| by_time(*now) < LEAST_BEHIND) else {
            return by_time(seconds);
        };
        if seconds <= now {
            return Share::of(seconds, now).within(Share(0), LEAST_BEHIND);
        }
        let to_come = Share::of(seconds - now, self.long - now);
        to_come.within(LEAST_BEHIND, Share::WHOLE)
    }

    pub(super) fn now(&self) -> Option<Share> {
        self.now.map(|now| self.at(now))
    }

    /// The marks over the lanes, at round numbers of what the plan counts in.
    pub(super) fn ticks(&self, starts: Option<Date>) -> Vec<Tick> {
        let ticks = match (self.scale, starts) {
            (Scale::Minutes | Scale::Hours, _) => self.round(),
            (Scale::Week, Some(first)) => self.weekdays(first),
            (Scale::Dates, Some(first)) => self.dates(first),
            (Scale::Days | Scale::Week | Scale::Dates, _) => self.numbered_days(),
        };
        ticks
            .into_iter()
            .filter(|tick| self.has_room(tick.at))
            .collect()
    }

    /// Whether a name fits at `at`, beside the one of the present.
    fn has_room(&self, at: Share) -> bool {
        self.now()
            .is_none_or(|now| at.0.abs_diff(now.0) >= NEAR_NOW)
    }

    /// `0`, `10`, `20 min`: the unit once, at the end. A plan of minutes that takes much longer
    /// goes on in hours.
    fn round(&self) -> Vec<Tick> {
        const MINUTES: [u64; 7] = [1, 2, 5, 10, 15, 20, 30];
        const HOURS: [u64; 5] = [1, 2, 3, 6, 12];
        const HALF_A_DAY: u64 = 12 * SECS_PER_HOUR;
        let fits = |every: &u64| self.long / every < TICKS;
        let minutes = MINUTES.map(|count| count * SECS_PER_MINUTE);
        let minutes = minutes.into_iter().filter(|_| self.scale == Scale::Minutes);
        let (every, unit, name) = match minutes.into_iter().find(fits) {
            Some(every) => (every, SECS_PER_MINUTE, "min"),
            None => {
                let hours = HOURS.map(|count| count * SECS_PER_HOUR);
                let halves = self.long / (HALF_A_DAY * TICKS) + 1;
                let every = hours.into_iter().find(fits);
                (every.unwrap_or(halves * HALF_A_DAY), SECS_PER_HOUR, "h")
            }
        };
        let marks = (0..=self.long / every).map(|nth| nth * every);
        self.named(marks, |at, _, is_last| match (at / unit, is_last) {
            (count, true) if count > 0 => format!("{count} {name}"),
            (count, _) => count.to_string(),
        })
    }

    /// `Day 1`, `4`, `7`, `Day 10`.
    fn numbered_days(&self) -> Vec<Tick> {
        const STEPS: [u64; 7] = [1, 2, 3, 5, 7, 14, 30];
        let days = self.long.div_ceil(SECS_PER_DAY).max(1);
        let fits = |every: &u64| (days - 1) / every < TICKS;
        // A reader takes the last mark for how long the plan is, so it goes on the last day when
        // one in the middle can stand beside it.
        let ends = |every: &u64| (days - 1).is_multiple_of(*every) && every * 2 < days;
        let mut every = STEPS.into_iter().filter(fits);
        let every = (every.clone().find(ends))
            .or_else(|| every.next())
            .unwrap_or_else(|| days.div_ceil(TICKS));
        let marks = (0..=(days - 1) / every).map(|nth| nth * every * SECS_PER_DAY);
        self.named(marks, |at, is_first, is_last| {
            let day = at / SECS_PER_DAY + 1;
            if is_first || is_last {
                format!("Day {day}")
            } else {
                day.to_string()
            }
        })
    }

    /// The marks that have room, each with its name, which `name` gives by its moment and whether
    /// it is the first or the last of them.
    fn named(
        &self,
        marks: impl Iterator<Item = u64>,
        name: impl Fn(u64, bool, bool) -> String,
    ) -> Vec<Tick> {
        let marks: Vec<u64> = marks.filter(|at| self.has_room(self.at(*at))).collect();
        let last = marks.len().saturating_sub(1);
        let ticks = marks.iter().enumerate().map(|(nth, at)| Tick {
            at: self.at(*at),
            label: name(*at, nth == 0, nth == last),
        });
        ticks.collect()
    }

    fn weekdays(&self, first: Date) -> Vec<Tick> {
        let days = 0..self.long.div_ceil(SECS_PER_DAY).max(1);
        let ticks = days.map(|day| Tick {
            at: self.at(day * SECS_PER_DAY),
            label: figures::short_weekday(day_after(first, day)),
        });
        ticks.collect()
    }

    /// The first day, and then one for each week while the line has room for them. In a longer
    /// plan, the first of each month: every second one, or third, when there are more than the line
    /// has room for.
    fn dates(&self, first: Date) -> Vec<Tick> {
        /// A month whose first day is nearer the start than this leaves its name to the start.
        const NEAR: u16 = 1_500;
        let tick = |day: u64| Tick {
            at: self.at(day * SECS_PER_DAY),
            label: figures::day(day_after(first, day), first.year()),
        };
        let days = self.long.div_ceil(SECS_PER_DAY);
        let marks: Vec<Tick> = if days <= TICKS * DAYS_OF_A_WEEK {
            let weeks = (1..=TICKS).map(|nth| nth * DAYS_OF_A_WEEK);
            weeks.filter(|day| *day < days).map(tick).collect()
        } else {
            let last = day_after(first, days.saturating_sub(1));
            let months = figures::months_between(first, last);
            let every = months.div_ceil(TICKS - 1).max(1);
            let firsts = (1..=months).step_by(usize::try_from(every).unwrap_or(1));
            let firsts = firsts.map(|month| tick(figures::days_to_month(first, month)));
            firsts.filter(|tick| tick.at.0 >= NEAR).collect()
        };
        std::iter::once(tick(0)).chain(marks).collect()
    }
}
