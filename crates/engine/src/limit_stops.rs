//! Which limits stopped the steps of a run, as its lists and the notices about it say it.
//!
//! The log says what a step had used, and might use, when it stopped. What a person reads is where
//! it stands now: beside the meter of whoever reached the limit, so the sentence and the bar of one
//! row show the same figures, and after what people granted since. A list has it with the run, so
//! it neither asks for each decision nor reads the limit out of a sentence.

use std::collections::BTreeMap;

use yunta_domain::event::{DecisionKind, EventBody, Failure, LimitStop, PublicEvent, StopReason};
use yunta_domain::fold::RunState;
use yunta_domain::grant::{cap_stop, who_reached};
use yunta_domain::id::{DecisionId, NodePath};
use yunta_domain::meter::Meter;
use yunta_domain::project_limit::ProjectLimit;
use yunta_domain::spend::Prices;
use yunta_protocol::usage::{LimitReachedView, UsageView};
use yunta_protocol::views::SessionView;

/// When a project that reached `limit` has room again, for a reader who has no clock of their own
/// beside it: `It starts again 2026-12-28 00:00 UTC.`
pub(crate) fn starts_again(limit: &ProjectLimit) -> String {
    let at = jiff::Timestamp::from_millisecond(limit.starts_again_at.as_millis())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .strftime("%Y-%m-%d %H:%M UTC");
    format!("It starts again {at}.")
}

/// Why nothing goes on in a project that reached `limit`: `The project reached its daily limit:
/// $50.20, over the project's limit of $50 a day. It starts again 2026-12-28 00:00 UTC.`
#[must_use]
pub fn project_stop(limit: &ProjectLimit, prices: Prices) -> String {
    let (title, says) = (limit.title(), limit.says(prices));
    format!("{title}: {says}. {}", starts_again(limit))
}

/// `event`, about a limit that stopped a step or a run, as it is sent to whoever sees `prices`: who
/// reached the limit, and none of its dollars when they are hidden. `None` for any other event.
#[must_use]
pub fn notice(event: PublicEvent, prices: Prices) -> Option<PublicEvent> {
    match event {
        PublicEvent::NodeFailed {
            node,
            visit,
            failure_kind,
            limit: Some(stop),
            says: _,
        } => Some(PublicEvent::NodeFailed {
            says: Some(cap_stop(&node, &stop, prices, None)),
            limit: (!stop.cap.is_hidden(prices)).then_some(stop),
            node,
            visit,
            failure_kind,
        }),
        PublicEvent::RunStopped { reason, says: _ } => {
            let says = match &reason {
                StopReason::Cap { cap } => who_reached(*cap, "A step"),
                StopReason::ProjectLimit(limit) => project_stop(limit, prices),
                StopReason::Person
                | StopReason::ProviderLimit { .. }
                | StopReason::EngineFault { .. } => return None,
            };
            Some(PublicEvent::RunStopped {
                reason: match prices {
                    Prices::Shown => reason,
                    Prices::Hidden => reason.without_prices(),
                },
                says: Some(says),
            })
        }
        PublicEvent::NodeFailed { limit: None, .. }
        | PublicEvent::RunStarted { .. }
        | PublicEvent::RunResumed
        | PublicEvent::RunFinished { .. }
        | PublicEvent::RunClosed
        | PublicEvent::NodeStarted { .. }
        | PublicEvent::NodeFinished { .. }
        | PublicEvent::DecisionOpened { .. }
        | PublicEvent::DecisionResolved { .. }
        | PublicEvent::PullRequestOpened { .. }
        | PublicEvent::FindingPosted { .. }
        | PublicEvent::MergeQueueMerged { .. }
        | PublicEvent::MergeQueueEvicted { .. }
        | PublicEvent::PrPostMergeReverted { .. } => None,
    }
}

struct Stop {
    /// As its failure says it.
    limit: LimitStop,
    /// What people had granted of it by then.
    granted: u64,
}

#[derive(Default)]
pub(crate) struct LimitStops<'e> {
    /// The last one of each step.
    steps: BTreeMap<&'e NodePath, Stop>,
    asked: BTreeMap<&'e DecisionId, &'e NodePath>,
    /// The step of the last one a person answered.
    answered: Option<&'e NodePath>,
}

/// A run as it is now.
pub(crate) struct Now<'a> {
    pub(crate) state: &'a RunState,
    pub(crate) usage: &'a UsageView,
    pub(crate) sessions: &'a [SessionView],
}

impl<'e> LimitStops<'e> {
    /// `state` is the run with `event` in it.
    pub(crate) fn hear(&mut self, event: &'e EventBody, state: &RunState) {
        match event {
            EventBody::NodeFailed {
                node,
                failure: Failure::Cap(limit),
                ..
            } => {
                let stop = Stop {
                    limit: *limit,
                    granted: state.granted(limit.cap, Some(node)),
                };
                self.steps.insert(node, stop);
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind: DecisionKind::Cap,
                node,
                ..
            } => {
                self.asked.insert(decision, node);
            }
            EventBody::DecisionResolved { decision, .. } => {
                if let Some(node) = self.asked.get(decision) {
                    self.answered = Some(node);
                }
            }
            _ => {}
        }
    }

    /// The limit `decision` asks about.
    pub(crate) fn asked_by(
        &self,
        decision: &DecisionId,
        now: &Now<'_>,
    ) -> Option<LimitReachedView> {
        self.reached_by(self.asked.get(decision)?, now)
    }

    /// The limit the run stopped at.
    pub(crate) fn stopped_the_run(&self, now: &Now<'_>) -> Option<LimitReachedView> {
        match now.state.stop_reason.as_ref()? {
            StopReason::Cap { .. } => self.reached_by(self.answered?, now),
            StopReason::ProjectLimit(limit) => Some(LimitReachedView::of_project(limit)),
            StopReason::Person
            | StopReason::ProviderLimit { .. }
            | StopReason::EngineFault { .. } => None,
        }
    }

    fn reached_by(&self, node: &NodePath, now: &Now<'_>) -> Option<LimitReachedView> {
        let Stop { limit, granted } = self.steps.get(node)?;
        let meter = now.meter_of(node, limit);
        let measured = (meter.as_ref().zip(limit.cap.measure())).and_then(|(meter, measure)| {
            // Nothing works by now, so what is set aside is of turns that nobody watches any more,
            // and the run is charged with it.
            let used = meter.spent.plus(meter.in_progress).plus(meter.reserved);
            Some((used.of(measure), meter.limit.of(measure)?))
        });
        let (used, allowed) = measured.unwrap_or_else(|| {
            let since = now.state.granted(limit.cap, Some(node));
            let since = since.saturating_sub(*granted);
            (limit.used, limit.allowed.saturating_add(since))
        });
        let stands = LimitStop {
            used,
            allowed,
            ..*limit
        };
        Some(LimitReachedView::of_run(node, &stands, meter))
    }
}

impl Now<'_> {
    /// The meter of whoever reached the limit of `stop`: the run's, or that of the last session of
    /// `node` that used all it could by then. That session ended there, and still shows its limit.
    fn meter_of(&self, node: &NodePath, stop: &LimitStop) -> Option<Meter> {
        let measure = stop.cap.measure()?;
        let meter = if stop.cap.belongs_to_run() {
            self.usage.meter.as_ref()
        } else {
            let of_the_step = self.sessions.iter().rev().filter(|it| it.node == *node);
            let mut meters = of_the_step.filter_map(|it| it.accounting.as_ref()?.meter.as_ref());
            meters.find(|meter| meter.spent.plus(meter.in_progress).of(measure) >= stop.allowed)
        };
        meter?.against_its_limit()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use yunta_domain::event::CapKind;
    use yunta_domain::project_limit::LimitPeriod;
    use yunta_domain::spend::{Measure, SpendLimit, Usd, Used};

    use super::*;

    fn micros(dollars: &str) -> u64 {
        Usd::parse(dollars).unwrap().micros()
    }

    /// Whoever hears that something stopped at a limit hears who reached it, as its decision says
    /// it, and when the project has room again. With prices hidden no figure of a cost goes out,
    /// in words or in the event itself, and tokens do.
    ///
    /// Reached by: `crates/domain/src/event.rs`, `crates/domain/src/grant.rs`, `crates/domain/src/project_limit.rs`
    #[test]
    fn a_notice_says_who_reached_the_limit() {
        let failed = |cap, used, allowed| EventBody::NodeFailed {
            node: NodePath::parse("sort").unwrap(),
            visit: 1,
            failure: Failure::Cap(LimitStop::at(cap, used, allowed)),
        };
        let stopped = |reason| EventBody::RunStopped { reason };
        let of_project = ProjectLimit::reached(
            LimitPeriod::Day,
            Used {
                cost: Usd::parse("$50.20").unwrap(),
                ..Used::default()
            },
            SpendLimit::only(Measure::Cost, micros("$50")),
            yunta_domain::id::Timestamp::example(),
        );
        let of_project = StopReason::ProjectLimit(of_project.unwrap());
        for (event, shown, hidden) in [
            (
                failed(CapKind::Cost, micros("$26.45"), micros("$25")),
                "The run reached its limit: $26.45, over the run's limit of $25",
                "The run reached its limit: 105% of the run's limit",
            ),
            (
                failed(CapKind::SessionTokens, 700_000, 600_000),
                "sort reached its limit: 700K tokens, over its limit of 600K for one session",
                "sort reached its limit: 700K tokens, over its limit of 600K for one session",
            ),
            (
                failed(CapKind::Visits, 3, 3),
                "The run reached its limit of visits. 3 visits, at the run's limit of 3",
                "The run reached its limit of visits. 3 visits, at the run's limit of 3",
            ),
            (
                stopped(StopReason::Cap { cap: CapKind::Cost }),
                "The run reached its limit",
                "The run reached its limit",
            ),
            (
                stopped(of_project),
                "The project reached its daily limit: $50.20, over the project's limit of $50 a \
                 day. It starts again 2026-01-01 00:00 UTC.",
                "The project reached its daily limit: 100% of the project's limit for a day. It \
                 starts again 2026-01-01 00:00 UTC.",
            ),
        ] {
            let sent = |prices| {
                let told = notice(event.to_public_event().unwrap(), prices).unwrap();
                serde_json::to_value(told).unwrap()
            };
            assert_eq!(sent(Prices::Shown)["says"], shown);
            let quiet = sent(Prices::Hidden);
            assert_eq!(quiet["says"], hidden);
            let says_a_cost = quiet.to_string().contains(&micros("$26.45").to_string());
            assert!(
                !says_a_cost && !quiet.to_string().contains("50.2"),
                "{quiet}"
            );
        }
        for event in [stopped(StopReason::Person), EventBody::RunClosed] {
            assert_eq!(
                notice(event.to_public_event().unwrap(), Prices::Shown),
                None
            );
        }
    }
}
