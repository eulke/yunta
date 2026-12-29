//! How long a run has been at work, and what the times of a plan count from.
//!
//! A run that waits for a person stands still, and one that stopped or waits for a day rests:
//! nobody works for it in that time, however long it takes. [`WorkingTime`] keeps the three apart while somebody
//! reads the log, one event after the other, so whoever folds a run counts it in the same pass.
//! The thread does, and the side chat takes the count from it.
//!
//! A [`Moment`] is a point of a run both ways: when it was, and how much work was behind it. A
//! [`Clock`] says which of the two a plan is told by. One with a first day counts from midnight of
//! that day and leaves nothing out, because its steps are told by their days. Any other counts the
//! seconds of work since its first step began.

use jiff::tz::TimeZone;
use yunta_domain::event::RunStatus;
use yunta_domain::fold::{RunState, Work};
use yunta_domain::id::{NodePath, Timestamp};
use yunta_domain::plan::PlanDocument;

/// The milliseconds of a second: the log counts in the first and a plan in the second.
const MS_PER_SECOND: i64 = 1_000;

/// A point of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Moment {
    /// Milliseconds the run had worked by then. First, so that moments sort by it.
    worked: i64,
    at: Timestamp,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Goes {
    #[default]
    Works,
    /// Nothing goes on until a person answers.
    Waits,
    /// Nobody works and nobody is asked: it stopped until somebody resumes it, or every step left
    /// waits for a day.
    Rests,
    /// Its log is closed.
    Ended,
}

/// How the time of a run went so far, read event by event.
#[derive(Debug, Clone, Default)]
pub(crate) struct WorkingTime {
    /// The last event heard, and what the run does since.
    last: Option<Timestamp>,
    goes: Goes,
    worked: i64,
    waited: i64,
}

impl WorkingTime {
    /// `state` already holds the event that happened `at`.
    pub(crate) fn hear(&mut self, state: &RunState, at: Timestamp) {
        let gone = self.since_the_last(at);
        match self.goes {
            Goes::Works => self.worked += gone,
            Goes::Waits => self.waited += gone,
            Goes::Rests | Goes::Ended => {}
        }
        // A clock that was set back takes no work away.
        self.last = self.last.max(Some(at));
        self.goes = match state.status {
            RunStatus::Finished | RunStatus::Closed => Goes::Ended,
            RunStatus::Stopped | RunStatus::Held => Goes::Rests,
            RunStatus::Running | RunStatus::Waiting if stands_still(state) => Goes::Waits,
            RunStatus::Running | RunStatus::Waiting => Goes::Works,
        };
    }

    /// When it is `now`. A run that ended is still at its last event.
    pub(crate) fn moment(&self, now: Timestamp) -> Moment {
        let works = self.goes == Goes::Works;
        let gone = if works { self.since_the_last(now) } else { 0 };
        Moment {
            worked: self.worked + gone,
            at: match (self.goes, self.last) {
                (Goes::Ended, Some(last)) => last,
                _ => now,
            },
        }
    }

    /// The milliseconds it did nothing but wait for a person, when it is `now`.
    pub(crate) fn waited(&self, now: Timestamp) -> i64 {
        let gone = if self.waits() {
            self.since_the_last(now)
        } else {
            0
        };
        self.waited + gone
    }

    /// Whether nothing goes on until a person answers.
    pub(crate) fn waits(&self) -> bool {
        self.goes == Goes::Waits
    }

    fn since_the_last(&self, at: Timestamp) -> i64 {
        let last = self.last.unwrap_or(at);
        at.as_millis().saturating_sub(last.as_millis()).max(0)
    }
}

impl Moment {
    /// The seconds of work from `earlier` to this one.
    pub(crate) fn work_since(self, earlier: Self) -> u64 {
        seconds(self.worked.saturating_sub(earlier.worked))
    }
}

/// What the times of a plan count from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Clock {
    /// Its first step. Only the work counts.
    Work(Moment),
    /// Midnight of its first day.
    Days(Timestamp),
}

impl Clock {
    /// For a plan whose building `began` then. `zone` is where its days begin.
    pub(crate) fn of(plan: &PlanDocument, began: Moment, zone: &TimeZone) -> Self {
        let midnight = plan
            .starts
            .and_then(|day| day.to_zoned_datetime(zone.clone()).ok());
        midnight.map_or(Self::Work(began), |midnight| {
            Self::Days(Timestamp::from_millis(
                midnight.timestamp().as_millisecond(),
            ))
        })
    }

    /// The second of the plan `moment` is at. What comes before the plan starts is at zero.
    pub(crate) fn second(self, moment: Moment) -> u64 {
        match self {
            Self::Work(began) => moment.work_since(began),
            Self::Days(midnight) => {
                let gone = moment.at.as_millis().saturating_sub(midnight.as_millis());
                seconds(gone)
            }
        }
    }
}

fn seconds(ms: i64) -> u64 {
    u64::try_from(ms / MS_PER_SECOND).unwrap_or_default()
}

/// Whether nothing goes on until a person answers: one agent of a step can ask while another
/// works, and a branch can stop at a gate while the other runs a command.
fn stands_still(state: &RunState) -> bool {
    let mut agents = state.active_sessions.keys();
    let mut steps = state.nodes.iter();
    // A step that is asked about does not hold the others of its node.
    let asks = |path: &NodePath| {
        let mut open = state.open_decisions.values();
        open.any(|open| open.node == *path && open.about.is_none())
    };
    state.status == RunStatus::Waiting
        && agents.all(|session| state.parked_sessions.contains_key(session))
        && steps.all(|(path, step)| {
            matches!(step.work, Work::None | Work::Asleep)
                || state.active_calls.contains_key(path)
                || asks(path)
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use yunta_domain::event::{Actor, DecisionKind, Event, EventBody, TaskRef};
    use yunta_domain::fold::{fold, OpenDecision};
    use yunta_domain::id::{DecisionId, RunId, Seq, SessionId, TaskId};

    use super::*;

    /// One agent of a step can wait for an answer while another works, and one branch while the
    /// other runs a command.
    #[test]
    fn a_run_stands_still_only_while_nothing_goes_on() {
        let (check, build) = (
            NodePath::parse("check").unwrap(),
            NodePath::parse("build").unwrap(),
        );
        let session = |id: &str| SessionId::parse(id).unwrap();
        let (asks, works) = (
            session("01J0000000000000000000ASKS"),
            session("01J000000000000000000W0RKS"),
        );
        let decision = DecisionId::parse("01J00000000000000000ANSWER").unwrap();
        let mut run = waiting();
        run.active_sessions.insert(asks.clone(), check.clone());
        run.parked_sessions.insert(asks, decision);
        assert!(stands_still(&run));

        run.active_sessions.insert(works.clone(), check);
        assert!(!stands_still(&run), "another agent of the step works");
        run.active_sessions.remove(&works);

        run.nodes.entry(build).or_default().work = Work::InFlight;
        assert!(!stands_still(&run), "a step of another branch runs");
    }

    /// A question about a step of the plan holds that step, and the node that builds the plan goes
    /// on with the others until all of them wait.
    #[test]
    fn a_node_that_asks_about_a_step_works_until_it_rests() {
        let build = NodePath::parse("build").unwrap();
        let decision = DecisionId::parse("01J00000000000000000ANSWER").unwrap();
        let mut run = waiting();
        run.nodes.entry(build.clone()).or_default().work = Work::InFlight;
        let asked = |about: Option<TaskRef>| OpenDecision {
            about,
            ..open_at(&decision, &build)
        };
        run.open_decisions.insert(decision.clone(), asked(None));
        assert!(stands_still(&run), "the node itself asks");

        let step = TaskRef {
            node: build.clone(),
            task: TaskId::parse("one").unwrap(),
            plan: Seq::FIRST,
        };
        run.open_decisions
            .insert(decision.clone(), asked(Some(step)));
        for (work, still) in [
            (Work::InFlight, false),
            (Work::Asleep, true),
            (Work::Woken, false),
        ] {
            run.nodes.entry(build.clone()).or_default().work = work;
            assert_eq!(stands_still(&run), still, "{work:?}");
        }
    }

    fn open_at(decision: &DecisionId, node: &NodePath) -> OpenDecision {
        let opened = Event {
            run: RunId::example(),
            seq: Seq::FIRST,
            at: second(0),
            actor: Actor::engine(),
            body: EventBody::DecisionOpened {
                decision: decision.clone(),
                decision_kind: DecisionKind::StartStep,
                node: node.clone(),
                menu: vec![],
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            },
        };
        fold(RunState::default(), &opened).open_decisions[decision].clone()
    }

    fn waiting() -> RunState {
        RunState {
            status: RunStatus::Waiting,
            ..RunState::default()
        }
    }

    fn with(status: RunStatus) -> RunState {
        RunState {
            status,
            ..RunState::default()
        }
    }

    fn second(at: i64) -> Timestamp {
        Timestamp::from_millis(at * MS_PER_SECOND)
    }

    /// Reached by: `crates/domain/src/fold.rs`
    #[test]
    fn only_the_work_counts_and_now_stands_where_the_work_does() {
        let mut time = WorkingTime::default();
        let mut hears = |state: &RunState, at: i64| {
            time.hear(state, second(at));
            time.clone()
        };
        let began = hears(&with(RunStatus::Running), 100).moment(second(100));
        let worked = |time: &WorkingTime, now: i64| time.moment(second(now)).work_since(began);

        let waits = hears(&waiting(), 160);
        assert_eq!(worked(&waits, 3_760), 60, "an hour of waiting is no work");
        assert!(waits.waits());
        assert_eq!(waits.waited(second(3_760)), 3_600 * MS_PER_SECOND);

        let goes_on = hears(&with(RunStatus::Running), 3_760);
        assert_eq!(worked(&goes_on, 3_770), 70);

        let stopped = hears(&with(RunStatus::Stopped), 3_780);
        assert_eq!(worked(&stopped, 9_999), 80);
        assert!(!stopped.waits(), "nobody is asked anything");
        assert_eq!(stopped.waited(second(9_999)), 3_600 * MS_PER_SECOND);

        hears(&with(RunStatus::Running), 9_999);
        let held = hears(&with(RunStatus::Held), 9_999);
        assert_eq!(worked(&held, 90_000), 80, "a day to come is no work");
        assert!(!held.waits(), "nobody is asked anything");

        let back = hears(&with(RunStatus::Running), 9_000);
        assert_eq!(worked(&back, 9_999), 80, "a clock set back takes nothing");

        let ended = hears(&with(RunStatus::Finished), 10_009);
        assert_eq!(worked(&ended, 99_999), 90);
        assert_eq!(ended.moment(second(99_999)).at, second(10_009));
    }

    #[test]
    fn a_plan_with_days_counts_from_midnight_where_the_machine_is() {
        let days = PlanDocument {
            starts: Some("2027-03-02".parse().unwrap()),
            ..PlanDocument::example()
        };
        let at = |at: &str| Moment {
            worked: 0,
            at: Timestamp::from_millis(at.parse::<jiff::Timestamp>().unwrap().as_millisecond()),
        };
        let zone = TimeZone::fixed(jiff::tz::offset(-3));
        let clock = Clock::of(&days, at("2027-03-01T12:00:00Z"), &zone);
        assert_eq!(clock.second(at("2027-03-02T03:00:00Z")), 0);
        assert_eq!(clock.second(at("2027-03-03T03:00:10Z")), 86_410);
        assert_eq!(
            clock.second(at("2027-03-01T23:00:00Z")),
            0,
            "before its day"
        );
    }
}
