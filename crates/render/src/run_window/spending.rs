//! What the run uses: the card of its meter, the plans behind it, and the amount of each step.
//!
//! The card shows at once what the run says of itself. What is left of the plans is the daemon's
//! to ask the CLIs for, so it comes after: first what the daemon holds, then what it reads again
//! where that is old. A window of a plan that has not come takes no room, and neither does one
//! that starts again while the card is open.

use yunta_domain::meter::Meter;
use yunta_domain::spend::Measure;
use yunta_protocol::methods::ProviderQuotasParams;
use yunta_protocol::thread::VisitState;
use yunta_protocol::usage::ProviderQuotasView;

use super::confirming::closest_limit;
use super::*;
use crate::usage::{
    by_model, parts, plan_windows, who_pays, ModelRow, NamedAmount, PartName, PlanWindow,
};

/// The button of the card that adds to the limit, and the title of what it opens.
pub const RAISE_THE_LIMIT: &str = "Raise the limit";
/// The button of the card that opens the record at its usage.
pub const OPEN_USAGE: &str = "Open Usage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageAct {
    /// Opens the card of the header's meter.
    Open,
    Close,
    /// [`RAISE_THE_LIMIT`].
    RaiseTheLimit,
    /// [`OPEN_USAGE`].
    OpenRecord,
}

/// What the card of the header's meter shows, from top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageCard {
    /// With what is left of the limit.
    pub meter: Meter,
    /// What the line of the meter does not say: the parts of its bar, when it has more than one,
    /// and the limit, when it is in both measures.
    pub parts: Vec<NamedAmount>,
    pub models: Vec<ModelRow>,
    /// Under [`crate::usage::YOUR_PLANS`].
    pub plans: Vec<PlanWindow>,
    pub who_pays: Option<&'static str>,
    /// Whether it offers [`RAISE_THE_LIMIT`].
    pub raises_the_limit: bool,
}

/// The amount of a step, beside its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAmount<'a> {
    /// What its sessions cost: `$2.33`.
    Cost(&'a str),
    /// What its agent, at work, used of a limit of its own: `$1.05 of $5`.
    OfItsLimit(&'a Meter),
}

/// The card, and what is known of the plans.
#[derive(Debug, Clone, Default)]
pub(super) struct Spending {
    open: bool,
    quotas: Option<ProviderQuotasView>,
    /// A `provider.quotas` is on its way.
    asked: bool,
}

impl Spending {
    pub(super) fn close(&mut self) {
        self.open = false;
    }

    /// An answer to what was asked before the link dropped never comes.
    pub(super) fn forget_the_read(&mut self) {
        self.asked = false;
    }
}

impl RunWindow {
    pub(super) fn usage_act(&mut self, act: UsageAct, now: Timestamp) -> Reaction {
        match act {
            UsageAct::Open if self.meter().is_some() => {
                self.spending.open = true;
                self.read_the_plans()
            }
            UsageAct::Open => Reaction::default(),
            UsageAct::Close => {
                self.spending.close();
                Reaction::default()
            }
            UsageAct::RaiseTheLimit if self.raises_the_limit() => {
                self.spending.close();
                self.raise_the_limit_of_the_run(now)
            }
            UsageAct::RaiseTheLimit => Reaction::default(),
            UsageAct::OpenRecord => {
                self.spending.close();
                Reaction {
                    open: Some(Opens::Usage),
                    ..Reaction::default()
                }
            }
        }
    }

    /// Asks for what is left of the plans while the card is open.
    pub(super) fn read_the_plans(&mut self) -> Reaction {
        let shows = self.open && self.spending.open && self.link == Link::Online;
        let may = self.role.can_invoke(Method::ProviderQuotas);
        if !shows || !may || self.spending.asked {
            return Reaction::default();
        }
        let refresh = match self.spending.quotas {
            None => Refresh::Never,
            Some(_) => Refresh::WhenOld,
        };
        self.spending.asked = true;
        Reaction::send(Call::ReadQuotas(ProviderQuotasParams {
            project: self.run.as_ref().and_then(|run| run.project.clone()),
            refresh,
        }))
    }

    /// What is left of the plans, as `refresh` asked for it.
    pub fn quotas_read(&mut self, refresh: Refresh, quotas: ProviderQuotasView) -> Reaction {
        self.spending.quotas = Some(quotas);
        self.spending.asked = false;
        if refresh == Refresh::Never {
            return self.read_the_plans();
        }
        Reaction::default()
    }

    /// Nobody said what is left of the plans. The card stays with what it had: the run goes on
    /// whether they are known or not.
    pub fn quotas_unread(&mut self) {
        self.spending.asked = false;
    }

    fn meter(&self) -> Option<&Meter> {
        self.run.as_ref()?.usage.meter.as_ref()
    }

    /// Whether the run has a limit in dollars or in tokens, and the reader may add to it.
    fn raises_the_limit(&self) -> bool {
        let limited = self.run.as_ref().and_then(closest_limit).is_some();
        limited && self.link == Link::Online && self.allows(&RunAct::RaiseLimit)
    }

    /// The card of the header's meter. `None` while it is closed.
    #[must_use]
    pub fn usage_card(&self, now: Timestamp) -> Option<UsageCard> {
        let run = self.run.as_ref().filter(|_| self.spending.open)?;
        let meter = run.usage.meter.clone()?;
        let quotas = self.spending.quotas.as_ref();
        Some(UsageCard {
            parts: unsaid_parts(&meter),
            models: by_model(&run.usage.models),
            plans: quotas
                .map(|quotas| plan_windows(run, quotas, now))
                .unwrap_or_default(),
            who_pays: who_pays(&run.usage),
            raises_the_limit: self.raises_the_limit(),
            meter,
        })
    }

    /// What the row of a step says it cost. An agent that works against a limit of its own says how
    /// close it is, so of several at once the one that runs away is seen.
    #[must_use]
    pub fn step_amount<'a>(&'a self, entry: &'a ThreadEntryBody) -> Option<StepAmount<'a>> {
        let ThreadEntryBody::Step {
            sessions,
            state,
            cost,
            ..
        } = entry
        else {
            return None;
        };
        let at_work = sessions
            .last()
            .filter(|_| *state == VisitState::Running)
            .and_then(|session| self.session_meter(session))
            .filter(|meter| meter.bar.is_some());
        at_work
            .map(StepAmount::OfItsLimit)
            .or(cost.as_deref().map(StepAmount::Cost))
    }

    fn session_meter(&self, session: &SessionId) -> Option<&Meter> {
        let mut sessions = self.run.iter().flat_map(|run| &run.sessions);
        let held = sessions.find(|held| held.id == *session)?;
        held.accounting.as_ref()?.meter.as_ref()
    }
}

fn unsaid_parts(meter: &Meter) -> Vec<NamedAmount> {
    let named = parts(meter);
    let of_the_bar = |name: PartName| match name {
        PartName::Spent | PartName::InProgress | PartName::Reserved => true,
        PartName::Left | PartName::Limit => false,
    };
    let split = named.iter().filter(|part| of_the_bar(part.name)).count() > 1;
    let both = meter.bar.is_some()
        && Measure::ALL
            .into_iter()
            .all(|measure| meter.limit.of(measure).is_some());
    named
        .into_iter()
        .filter(|part| match part.name {
            PartName::Limit => both,
            name => split && of_the_bar(name),
        })
        .collect()
}
