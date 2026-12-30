//! What was used, by whom and in which steps, and what is known of prices and plans.
//!
//! [`UsageView::of`] and [`StatsView::of`] build their views from what the log keeps and from what
//! the turns under way used so far, so whoever answers a request only gathers those two and every
//! rule is one function of this file: which turns are in progress, who pays, what a model with no
//! name is called, and the order of the lists. The words and the bar are the
//! [`Meter`]'s. The alternative, each reader adding up the sessions of a run, gives the same run
//! two totals.
//!
//! An open turn is in progress while somebody watches it. One that lost its CLI used at least what
//! it said last, so that part counts as spent, and the total says it is the least it can be.
//!
//! Who may not see prices gets the same views without them, from the `without_prices` of each: a
//! screen draws what it has, and never decides what to hide.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::event::{CapKind, LimitStop, RunStatus};
use yunta_domain::fold::{RunState, SessionOrigin, SessionSpend};
use yunta_domain::grant::{at_cap, who_reached};
use yunta_domain::id::{NodePath, ProviderId, RunId, SessionId, TaskId, Timestamp};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::model::name_of;
use yunta_domain::plan::PlanDocument;
use yunta_domain::project_limit::ProjectLimit;
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{
    tokens_reading, Billing, ChosenLimit, CostByKind, CostSource, LimitChoice, Measure, ModelSpend,
    Prices, Rate, Spend, SpendLimit, TokenTotals, Used,
};

use crate::views::ExecutionPlan;

/// What people read for a model nobody named: its CLI chose it and did not say which.
const UNKNOWN_MODEL: &str = "Unknown model";

/// What a run used, by whom and in which steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UsageView {
    /// Absent when nothing was used and nothing limits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<Meter>,
    /// The part of the meter's limit that people granted.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub granted: SpendLimit,
    /// Who pays. Absent when its turns differ or nobody knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// By cost, then by tokens, the largest first.
    pub models: Vec<ModelUsageView>,
    /// By cost, then by tokens, the largest first. A step that used nothing is not there.
    pub steps: Vec<StepUsageView>,
}

/// What one model of one provider used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelUsageView {
    pub provider: String,
    /// What people call it: `Claude Code` for `claude`.
    pub provider_name: String,
    /// The CLI it runs, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    /// The ID its provider gives it. Absent when nobody said which model it was, and when several
    /// of its IDs answered, as two dates of one version do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What people call it: `Fable 5.2`.
    pub model_name: String,
    /// How many sessions used it. One session can use several models.
    pub sessions: u32,
    pub tokens: TokenTotals,
    /// All of it, `in_progress` included.
    pub used: Used,
    /// By the turns under way.
    pub in_progress: Used,
    /// What each kind of token cost. Absent when nobody publishes a rate that tells them apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_by_kind: Option<CostByKind>,
    /// Where its cost comes from: one, or more when a price changed hands along the run.
    pub sources: Vec<CostSource>,
}

/// What the sessions of one step used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepUsageView {
    /// A step inside a call has the path of the call before its own.
    pub node: NodePath,
    /// All of it, `in_progress` included.
    pub used: Used,
    /// By the turns under way.
    pub in_progress: Used,
}

/// What the runs of a project used in all, returned by `run.stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StatsView {
    pub runs: usize,
    pub sessions: usize,
    pub wall_ms: u64,
    /// Absent when no usage is recorded. Runs have a limit each, so this one has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<Meter>,
    /// By cost, then by tokens, the largest first.
    pub models: Vec<ModelUsageView>,
}

/// What the last runs of a workflow used, returned by `workflow.usage`: what a person looks at
/// before limiting the next one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowUsageView {
    /// The newest first, at most [`PAST_SHOWN`].
    pub runs: Vec<PastRunUsage>,
    pub steps: Vec<PastStepUsage>,
}

/// How many past runs of a workflow, and past sessions of a step, `workflow.usage` answers with:
/// enough to tell a usual amount from an odd one, and few enough to draw beside a limit.
pub const PAST_SHOWN: usize = 6;

/// What one past run of a workflow used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PastRunUsage {
    pub run: RunId,
    pub started_at: Timestamp,
    /// A run that has not finished can still use more.
    pub status: RunStatus,
    /// Absent when it has no usage recorded: it used nothing, or its turns were cut before they
    /// said what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<Meter>,
}

/// What the last sessions of one step used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PastStepUsage {
    pub node: NodePath,
    /// The newest first, at most [`PAST_SHOWN`].
    pub sessions: Vec<PastSessionUsage>,
}

/// What one past session of a step used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PastSessionUsage {
    pub run: RunId,
    pub session: SessionId,
    pub started_at: Timestamp,
    /// Absent when it has no usage recorded: it used nothing, or its turns were cut before they
    /// said what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<Meter>,
}

/// What the daemon knows of prices, returned by `provider.prices`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderPricesView {
    /// The models the agent profiles of the project stand for and the ones its runs used, by provider.
    /// A model that costs more over some context has a row for each rate.
    pub models: Vec<ModelPriceView>,
    /// When the list of published prices was downloaded. Absent while the copy that comes with
    /// Yunta is the one in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
    /// Whether the daemon asks for a newer list. The configuration can turn it off.
    pub updates: bool,
    /// Why the last download failed. The list in use stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The organization hides prices from who reads this, so no model has its rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// What one model costs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelPriceView {
    pub provider: ProviderId,
    /// What people call it: `Claude Code` for `claude`.
    pub provider_name: String,
    /// The CLI it runs, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    pub model: String,
    /// What people call it: `Fable 5.2`.
    pub model_name: String,
    /// The tokens a request has to send for this rate to hold. Absent for the one that holds
    /// below that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_context: Option<u64>,
    /// Absent when nobody publishes a price for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<Rate>,
    /// Where the cost of a turn of it comes from. A model whose CLI reports the cost can have a
    /// published `rate` too, which tells its kinds of token apart.
    pub source: CostSource,
}

/// What is left of each plan, returned by `provider.quotas`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderQuotasView {
    pub providers: Vec<ProviderQuotaView>,
}

/// What is left of the plan a person has with one provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderQuotaView {
    pub provider: ProviderId,
    /// What people call it: `Claude Code` for `claude`.
    pub provider_name: String,
    /// The CLI it runs, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    /// Who its turns are billed to. Absent when its CLI does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// Empty when its CLI names none, as with an API key.
    pub windows: Vec<QuotaWindow>,
    /// When its CLI said so. Absent when nobody has asked it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<Timestamp>,
    /// Why its CLI brought no newer reading the last time somebody asked it, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Its CLI is not on the machine that runs Yunta, so nobody can ask it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_installed: bool,
}

/// A window of a plan that is nearly used and limits a model a run would use. It never stops a
/// start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LowQuotaView {
    pub provider: ProviderId,
    /// What people call it: `Claude Code` for `claude`.
    pub provider_name: String,
    /// The CLI it runs, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    pub window: QuotaWindow,
}

/// Who set a measure of the limit a run starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitOrigin {
    /// `max_cost` and `max_tokens` of the workflow.
    Workflow,
    /// The `limits` of a configuration.
    Configuration,
    /// The person who starts it, for this run.
    Person,
    /// The organization's ceiling, tighter than the others.
    Organization,
}

/// A limit that was reached, as a list says it without reading the decision about it: who reached
/// it, how far it got and what makes room. Not the limit of a provider's account, whose run says
/// when there is quota again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LimitReachedView {
    /// `The run reached its limit`, `sort reached its limit`, `The project reached its daily
    /// limit`.
    pub title: String,
    /// Where it stands now, with what people granted since: `$26.45, over the run's limit of
    /// $25`, `30m 1s of wall time, over its limit of 30m`.
    pub says: String,
    /// What whoever reached it used of it. Absent for a limit no meter counts, as time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<Meter>,
    pub room: LimitRoom,
    /// `says` for who may not see prices. The daemon words both, and one of them leaves it.
    #[serde(skip)]
    #[schemars(skip)]
    hidden: String,
}

/// What makes room in a limit that was reached, for the run to go on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LimitRoom {
    /// A grant of it, as `run.grant` names it.
    Grant {
        cap: CapKind,
        /// The step whose limit it is. Absent for one of the whole run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodePath>,
        /// People granted enough since, so it does not stop there again.
        given: bool,
    },
    /// The next day or month of the project's limit. Only the organization makes room before.
    NextPeriod { starts_at: Timestamp },
}

/// The rest of a plan that may not fit in what its run has left, by what its own steps used so far.
/// Not the forecast of the plan's card, which comes from earlier runs and is there before any step
/// starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanFitView {
    /// `$9.40 left. At the average so far, the 4 steps that did not start may use about $11.20.`
    pub line: String,
    /// What the run used of the limit the plan may not fit in. With two, the one that falls
    /// shorter, which can be another than the one its usage shows.
    pub meter: Meter,
    /// What the steps that did not start may use, in the unit of `meter.bar`.
    pub expected: u64,
    /// How many steps did not start.
    pub steps: u64,
}

impl PlanFitView {
    /// Whether the steps of `plan` that did not start at `node` may not fit in what the run of
    /// `state` has left, by what each one that started used on average so far. `live` and
    /// `organization` are as in [`UsageView::of`], and nobody does the steps of `left_out` any
    /// more. `None` when the others fit in every limit, when all started, and when none did.
    #[must_use]
    pub fn of(
        state: &RunState,
        live: &BTreeMap<SessionId, Spend>,
        organization: SpendLimit,
        node: &NodePath,
        plan: &PlanDocument,
        left_out: &BTreeSet<TaskId>,
    ) -> Option<Self> {
        let mut started = BTreeSet::new();
        let mut used = Used::default();
        for (session, kept) in &state.sessions {
            let origin = kept.origin.as_ref().filter(|origin| origin.node == *node);
            let Some(task) = origin.and_then(|origin| origin.task.as_ref()) else {
                continue;
            };
            started.insert(task);
            used = used.plus(kept.spent.used());
            if let Some(open) = OpenTurn::of(state, session, live.get(session)) {
                used = used.plus(open.used.used());
            }
        }
        // What somebody else does uses nothing of the run.
        let of_an_agent = plan.steps.iter().filter(|step| step.is_built());
        let waiting = of_an_agent
            .map(|step| &step.id)
            .filter(|step| !started.contains(step) && !left_out.contains(step));
        let steps = u64::try_from(waiting.count()).ok().filter(|it| *it > 0)?;
        let average_of = u64::try_from(started.len()).ok().filter(|it| *it > 0)?;

        let kept = state.config.limits.downstream.as_used();
        let metered = run_metered(state, live, organization);
        let metered = Metered {
            // The plan leaves it to what comes after it.
            reserved: metered.reserved.plus(kept),
            ..metered
        };
        let taken = metered
            .spent
            .plus(metered.in_progress)
            .plus(metered.reserved);
        let short = Measure::ALL.into_iter().filter_map(|measure| {
            let limit = metered.limit.of(measure)?;
            let left = limit.saturating_sub(taken.of(measure));
            let expected = used.of(measure).saturating_mul(steps).div_ceil(average_of);
            (expected > left).then_some((measure, limit, left, expected))
        });
        // The one that has the smaller part of what the steps need.
        let (measure, limit, _, expected) =
            short.min_by(|(_, _, left, needs), (_, _, other_left, other_needs)| {
                let part = u128::from(*left) * u128::from(*other_needs);
                part.cmp(&(u128::from(*other_left) * u128::from(*needs)))
            })?;
        let meter = Meter::read(Metered {
            limit: SpendLimit::only(measure, limit),
            ..metered
        })?;
        let mut left = sentence_start(meter.left.as_deref()?);
        if metered.spent.plus(metered.in_progress).of(measure) > limit {
            left.push_str(" the limit");
        } else if kept.of(measure) > 0 {
            left.push_str(" for the plan");
        }
        let amount = match measure {
            Measure::Cost => measure.rounded(expected),
            Measure::Tokens => format!("{} tokens", measure.rounded(expected)),
        };
        Some(Self {
            line: format!("{left}. {} about {amount}.", rest_of_plan(steps)),
            meter,
            expected,
            steps,
        })
    }

    /// The same for who may not see prices: that it may not fit, and no amount of a cost.
    #[must_use]
    pub fn without_prices(self) -> Self {
        let in_dollars = self.meter.measure == Measure::Cost;
        let whole = self.meter.bar.map(|bar| bar.limit);
        let meter = self.meter.without_prices();
        if !in_dollars {
            return Self { meter, ..self };
        }
        // The bar of a cost with no prices is a share of its limit, so this is one too.
        let share = meter.bar.zip(whole).map(|(bar, whole)| {
            let share = u128::from(self.expected) * u128::from(bar.limit);
            u64::try_from(share.div_ceil(u128::from(whole.max(1)))).unwrap_or(u64::MAX)
        });
        Self {
            line: format!("{} more than what is left.", rest_of_plan(self.steps)),
            expected: share.unwrap_or_default(),
            meter,
            ..self
        }
    }
}

impl LimitReachedView {
    /// The limit that stopped `node`, with the figures `stop` has now.
    #[must_use]
    pub fn of_run(node: &NodePath, stop: &LimitStop, meter: Option<Meter>) -> Self {
        let cap = stop.cap;
        Self {
            title: who_reached(cap, node.as_str()),
            says: at_cap(stop, Prices::Shown),
            hidden: at_cap(stop, Prices::Hidden),
            meter,
            room: LimitRoom::Grant {
                cap,
                node: (!cap.belongs_to_run()).then(|| node.clone()),
                given: stop.has_room(),
            },
        }
    }

    /// The organization's limit that the project of a run reached.
    #[must_use]
    pub fn of_project(limit: &ProjectLimit) -> Self {
        Self {
            title: limit.title(),
            says: limit.says(Prices::Shown),
            hidden: limit.says(Prices::Hidden),
            meter: limit.meter(),
            room: LimitRoom::NextPeriod {
                starts_at: limit.starts_again_at,
            },
        }
    }

    /// Who reached it and how far it got, in one line: `The run reached its limit: $26.45, over
    /// the run's limit of $25`.
    #[must_use]
    pub fn in_a_line(&self) -> String {
        format!("{}: {}", self.title, self.says)
    }

    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            says: self.hidden.clone(),
            meter: self.meter.map(Meter::without_prices),
            ..self
        }
    }
}

/// `words` as the start of a sentence.
fn sentence_start(words: &str) -> String {
    let mut rest = words.chars();
    let first = rest.next().into_iter().flat_map(char::to_uppercase);
    first.chain(rest).collect()
}

/// Who may use what an estimate says, up to its amount.
fn rest_of_plan(steps: u64) -> String {
    let who = if steps == 1 {
        "the step".to_string()
    } else {
        format!("the {steps} steps")
    };
    format!("At the average so far, {who} that did not start may use")
}

impl UsageView {
    /// What the run of `state` used. `live` is what the turns under way used so far, by session,
    /// and `organization` is what the organization lets any run use, which holds beside the run's
    /// own limit.
    #[must_use]
    pub fn of(
        state: &RunState,
        live: &BTreeMap<SessionId, Spend>,
        organization: SpendLimit,
    ) -> Self {
        let tally = Tally::of(state, live);
        let metered = tally.metered(state, organization);
        let frozen = state.config.limits.run.tighter(organization);
        let granted = SpendLimit::each(|measure| {
            let limit = metered.limit.of(measure)?;
            let granted = limit.saturating_sub(frozen.of(measure)?);
            (granted > 0).then_some(granted)
        });
        Self {
            meter: Meter::read(metered),
            granted,
            billing: tally.billing(),
            steps: tally.steps(),
            models: tally.models(),
        }
    }

    /// What it cost as one sentence, for a line that has no bar: `$26.45`, and by provider when
    /// more than one worked: `$26.45, Claude Code $16.75 and Antigravity $9.69`. `None` when
    /// nothing was used.
    #[must_use]
    pub fn cost_in_words(&self) -> Option<String> {
        let meter = self.meter.as_ref()?;
        let total = cost_in_words(meter.spent.plus(meter.in_progress), meter.at_least)?;
        let mut providers: Vec<(&str, &str, Used)> = Vec::new();
        for model in &self.models {
            let provider = model.provider.as_str();
            match providers.iter_mut().find(|(id, ..)| *id == provider) {
                Some((_, _, used)) => *used = used.plus(model.used),
                None => providers.push((provider, &model.provider_name, model.used)),
            }
        }
        let parts: Vec<String> = providers
            .iter()
            .map(|(_, name, used)| {
                if used.has_no_price() {
                    format!("{name} {} tokens", tokens_reading(used.tokens))
                } else {
                    format!("{name} {}", used.cost.reading())
                }
            })
            .collect();
        Some(match parts.as_slice() {
            [] | [_] => total,
            [first @ .., last] => format!("{total}, {} and {last}", first.join(", ")),
        })
    }

    /// The same for who may not see prices: its tokens, and how close the run is to its limit.
    #[must_use]
    pub fn without_prices(self) -> Self {
        let mut models: Vec<_> = self
            .models
            .into_iter()
            .map(ModelUsageView::without_prices)
            .collect();
        let mut steps: Vec<_> = self
            .steps
            .into_iter()
            .map(StepUsageView::without_prices)
            .collect();
        // The order by cost says which one costs more.
        largest_first(&mut models, |model| model.used);
        largest_first(&mut steps, |step| step.used);
        Self {
            meter: self.meter.map(Meter::without_prices),
            granted: self.granted.without_prices(),
            billing: None,
            models,
            steps,
        }
    }
}

impl ModelUsageView {
    /// The same for who may not see prices: its tokens.
    fn without_prices(self) -> Self {
        Self {
            used: self.used.without_prices(),
            in_progress: self.in_progress.without_prices(),
            cost_by_kind: None,
            sources: Vec::new(),
            ..self
        }
    }
}

impl StepUsageView {
    /// The same for who may not see prices: its tokens.
    fn without_prices(self) -> Self {
        Self {
            used: self.used.without_prices(),
            in_progress: self.in_progress.without_prices(),
            ..self
        }
    }
}

impl StatsView {
    /// What `runs` used in all, and how long they took.
    #[must_use]
    pub fn of<'a>(runs: impl IntoIterator<Item = &'a RunState>, wall_ms: u64) -> Self {
        let mut tally = Tally::default();
        let mut counted = 0;
        let mut sessions = 0;
        for state in runs {
            counted += 1;
            sessions += state.sessions.len();
            tally.add(state, &BTreeMap::new());
        }
        let spent = tally.spent.used().plus(tally.in_progress.used());
        Self {
            runs: counted,
            sessions,
            wall_ms,
            meter: amount_alone(spent, tally.at_least),
            models: tally.models(),
        }
    }

    /// The same for who may not see prices: its tokens.
    #[must_use]
    pub fn without_prices(self) -> Self {
        let mut models: Vec<_> = self
            .models
            .into_iter()
            .map(ModelUsageView::without_prices)
            .collect();
        largest_first(&mut models, |model| model.used);
        Self {
            meter: self.meter.map(Meter::without_prices),
            models,
            ..self
        }
    }
}

impl WorkflowUsageView {
    /// The same for who may not see prices: its tokens.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        let runs = self.runs.iter_mut().map(|run| &mut run.meter);
        let steps = self.steps.iter_mut();
        let sessions = steps.flat_map(|step| &mut step.sessions);
        for meter in runs.chain(sessions.map(|session| &mut session.meter)) {
            *meter = meter.take().map(Meter::without_prices);
        }
        self
    }
}

impl LimitOrigin {
    /// The limit a run starts with, and who set it in each measure: the tighter of the
    /// `configuration` and the `workflow`, or what the `person` says instead, under what the
    /// `organization` lets any run use.
    #[must_use]
    pub fn settle(
        configuration: SpendLimit,
        workflow: SpendLimit,
        person: &ChosenLimit,
        organization: SpendLimit,
    ) -> (SpendLimit, BTreeMap<Measure, Self>) {
        let configured = configuration.tighter(workflow);
        let limit = person.over(configured).tighter(organization);
        let origin = |measure: Measure| {
            let holds = limit.of(measure);
            if holds.is_some() && holds != person.over(configured).of(measure) {
                return Some(Self::Organization);
            }
            match person.of(measure) {
                LimitChoice::NoLimit | LimitChoice::Allowed(_) => Some(Self::Person),
                LimitChoice::Kept if holds.is_none() => None,
                LimitChoice::Kept if holds == workflow.of(measure) => Some(Self::Workflow),
                LimitChoice::Kept => Some(Self::Configuration),
            }
        };
        let origins = Measure::ALL
            .into_iter()
            .filter_map(|measure| Some((measure, origin(measure)?)));
        (limit, origins.collect())
    }
}

impl LowQuotaView {
    /// The windows of `quotas` that are nearly used at `now` and limit a model a session of `plan`
    /// starts with.
    #[must_use]
    pub fn of_plan(plan: &ExecutionPlan, quotas: &ProviderQuotasView, now: Timestamp) -> Vec<Self> {
        let models = plan.starts_with();
        let limits = |quota: &ProviderQuotaView, window: &QuotaWindow| {
            models.iter().any(|(provider, model)| {
                **provider == quota.provider
                    && match model {
                        Some(model) => window.limits(model.cli, &model.id),
                        // Nobody knows yet which model it is, so only what limits them all does.
                        None => window.models.is_empty(),
                    }
            })
        };
        quotas
            .providers
            .iter()
            .flat_map(|quota| {
                let windows = quota.windows.iter();
                windows
                    .filter(|window| window.is_low() && window.holds_at(now))
                    .filter(|window| limits(quota, window))
                    .map(|window| Self {
                        provider: quota.provider.clone(),
                        provider_name: quota.provider_name.clone(),
                        cli: quota.cli,
                        window: window.clone(),
                    })
            })
            .collect()
    }
}

impl ProviderPricesView {
    /// The same for who may not see prices: which models there are, and no rate.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        self.models.retain(|model| model.over_context.is_none());
        for model in &mut self.models {
            model.rate = None;
        }
        self.hidden = true;
        self
    }
}

/// The figures of the meter of the run of `state`: what a grant to it is measured against. `live`
/// and `organization` are as in [`UsageView::of`].
#[must_use]
pub fn run_metered(
    state: &RunState,
    live: &BTreeMap<SessionId, Spend>,
    organization: SpendLimit,
) -> Metered {
    Tally::of(state, live).metered(state, organization)
}

/// The figures of the meter of one session: what it used against `own`, the limit its step sets
/// for each session, and the run's for all of them. `live` is what its turn under way used so far.
#[must_use]
pub fn session_metered(
    state: &RunState,
    session: &SessionId,
    live: Option<&Spend>,
    own: SpendLimit,
) -> Metered {
    let kept = state.sessions.get(session);
    let origin = kept.and_then(|kept| kept.origin.as_ref());
    let open = OpenTurn::of(state, session, live);
    let mut spent = kept.map(|kept| kept.spent.clone()).unwrap_or_default();
    let mut in_progress = Used::default();
    let mut lost = false;
    if let Some(open) = &open {
        if open.under_way {
            in_progress = open.used.used();
        } else {
            spent.merge(&open.used);
            lost = true;
        }
    }
    let goes_on = !state.status.is_final()
        && (live.is_some()
            || state.active_sessions.contains_key(session)
            || state.parked_sessions.contains_key(session));
    Metered {
        spent: spent.used(),
        in_progress,
        // It sets aside its own limit, which is what the meter is drawn against.
        reserved: Used::default(),
        limit: origin.map_or(SpendLimit::NONE, |origin| {
            state.session_limit(&origin.node, own)
        }),
        at_least: lost || kept.is_some_and(|kept| kept.at_least),
        ended: !goes_on,
    }
}

/// What was used, with no limit beside it: a run or a session of the past, or several together.
/// `at_least` says that a turn never said what it used. `None` when nothing was used.
#[must_use]
pub fn amount_alone(used: Used, at_least: bool) -> Option<Meter> {
    Meter::read(Metered {
        spent: used,
        at_least,
        ended: true,
        ..Metered::default()
    })
}

/// What `sessions` of a run cost together, for a line that has no bar: `$2.33`, `4.10M tokens, no
/// price`. `live` is what the turns under way used so far. `None` when they used nothing.
#[must_use]
pub fn sessions_cost<'a>(
    state: &RunState,
    sessions: impl IntoIterator<Item = &'a SessionId>,
    live: &BTreeMap<SessionId, Spend>,
) -> Option<String> {
    sessions_meter(state, sessions, live).map(|meter| meter.reader)
}

/// What `sessions` of a run used together, with no limit beside it. `live` is what the turns under
/// way used so far. `None` when they used nothing.
#[must_use]
pub fn sessions_meter<'a>(
    state: &RunState,
    sessions: impl IntoIterator<Item = &'a SessionId>,
    live: &BTreeMap<SessionId, Spend>,
) -> Option<Meter> {
    let mut spent = Spend::default();
    let mut at_least = false;
    for session in sessions {
        if let Some(kept) = state.sessions.get(session) {
            spent.merge(&kept.spent);
            at_least |= kept.at_least;
        }
        if let Some(open) = OpenTurn::of(state, session, live.get(session)) {
            spent.merge(&open.used);
            at_least |= !open.under_way;
        }
    }
    amount_alone(spent.used(), at_least)
}

/// What `used` cost, in words. `None` when it is nothing.
fn cost_in_words(used: Used, at_least: bool) -> Option<String> {
    amount_alone(used, at_least).map(|meter| meter.reader)
}

/// A turn that started and did not say what it used in all.
struct OpenTurn {
    /// What it said last.
    used: Spend,
    /// What it set aside beyond that.
    reserved: Used,
    /// Somebody watches it, so it goes on using.
    under_way: bool,
}

impl OpenTurn {
    /// The open turn of `session`, when it has one.
    fn of(state: &RunState, session: &SessionId, live: Option<&Spend>) -> Option<Self> {
        let allocation = state.allocations.get(session);
        if allocation.is_none() && live.is_none() {
            return None;
        }
        let used = live
            .filter(|live| !live.is_empty())
            .or_else(|| state.partial_usage.get(session))
            .cloned()
            .unwrap_or_default();
        let reserved = allocation.map_or(SpendLimit::NONE, |(_, turn)| turn.reserved);
        let watched = live.is_some() || state.active_sessions.contains_key(session);
        Some(Self {
            reserved: reserved.left(&used.used()).as_used(),
            used,
            under_way: state.status.is_live() && watched,
        })
    }
}

/// What several sessions used, as it is added up for a view.
#[derive(Default)]
struct Tally {
    spent: Spend,
    in_progress: Spend,
    reserved: Used,
    at_least: bool,
    /// What the turns of each provider said of who pays, and whether a turn that did not end yet
    /// used something of it.
    payers: BTreeMap<String, (BTreeSet<Option<Billing>>, bool)>,
    /// By provider and by what people call the model: one goes by several IDs.
    models: BTreeMap<(String, String), ModelTally>,
    steps: BTreeMap<NodePath, StepTally>,
}

#[derive(Default)]
struct ModelTally {
    provider_name: String,
    cli: Option<KnownCli>,
    model: Option<String>,
    sessions: u32,
    spent: Spend,
    in_progress: Spend,
}

#[derive(Default)]
struct StepTally {
    spent: Spend,
    in_progress: Spend,
}

impl Tally {
    fn of(state: &RunState, live: &BTreeMap<SessionId, Spend>) -> Self {
        let mut tally = Self::default();
        tally.add(state, live);
        tally
    }

    /// Of the one run it has, whose state is `state`.
    fn metered(&self, state: &RunState, organization: SpendLimit) -> Metered {
        let ended = state.status.is_final();
        Metered {
            spent: self.spent.used(),
            in_progress: self.in_progress.used(),
            reserved: if ended {
                Used::default()
            } else {
                self.reserved
            },
            limit: state.run_limit().tighter(organization),
            at_least: self.at_least,
            ended,
        }
    }

    fn add(&mut self, state: &RunState, live: &BTreeMap<SessionId, Spend>) {
        let nothing = SessionSpend::default();
        let sessions: BTreeSet<&SessionId> = state
            .sessions
            .keys()
            .chain(state.allocations.keys())
            .chain(live.keys())
            .collect();
        for session in sessions {
            let kept = state.sessions.get(session).unwrap_or(&nothing);
            let mut spent = kept.spent.clone();
            let mut in_progress = Spend::default();
            self.at_least |= kept.at_least;
            let open = OpenTurn::of(state, session, live.get(session));
            let open_used = open.as_ref().is_some_and(|open| !open.used.is_empty());
            if let Some(open) = open {
                self.reserved = self.reserved.plus(open.reserved);
                if open.under_way {
                    in_progress = open.used;
                } else {
                    spent.merge(&open.used);
                    self.at_least = true;
                }
            }
            self.spent.merge(&spent);
            self.in_progress.merge(&in_progress);
            // A session the log never opened has no provider and no step to put its use under, so
            // only the total has it.
            if let Some(origin) = &kept.origin {
                let provider = origin.provider.to_string();
                let (said, open) = self.payers.entry(provider).or_default();
                said.extend(&kept.billing);
                *open |= open_used;
                self.add_to_models(origin, &spent, &in_progress);
                if !(spent.is_empty() && in_progress.is_empty()) {
                    let step = self.steps.entry(origin.node.clone()).or_default();
                    step.spent.merge(&spent);
                    step.in_progress.merge(&in_progress);
                }
            }
        }
    }

    fn add_to_models(&mut self, origin: &SessionOrigin, spent: &Spend, in_progress: &Spend) {
        let mut counted = BTreeSet::new();
        let ended = spent.iter().map(|entry| (entry, false));
        let under_way = in_progress.iter().map(|entry| (entry, true));
        for (entry, under_way) in ended.chain(under_way) {
            let model = entry.model.as_ref().or(origin.model.as_ref());
            let name = model.map_or_else(
                || UNKNOWN_MODEL.to_string(),
                |model| name_of(origin.cli, model),
            );
            let key = (origin.provider.to_string(), name);
            let row = self
                .models
                .entry(key.clone())
                .or_insert_with(|| ModelTally {
                    provider_name: provider_name(&origin.provider, origin.cli),
                    cli: origin.cli,
                    model: model.cloned(),
                    ..ModelTally::default()
                });
            if row.model.as_ref() != model {
                row.model = None;
            }
            if counted.insert(key) {
                row.sessions = row.sessions.saturating_add(1);
            }
            let part = if under_way {
                &mut row.in_progress
            } else {
                &mut row.spent
            };
            part.add(entry.clone());
        }
    }

    /// Who pays, when every turn that used something says the same. A turn says it when it ends,
    /// so one that is open is taken to be paid as the others of its provider.
    fn billing(&self) -> Option<Billing> {
        let mut payers = BTreeSet::new();
        for (said, open) in self.payers.values() {
            payers.extend(said);
            if *open && said.is_empty() {
                payers.insert(None);
            }
        }
        let first = payers.pop_first()?;
        first.filter(|_| payers.is_empty())
    }

    fn steps(&self) -> Vec<StepUsageView> {
        let mut steps: Vec<_> = self
            .steps
            .iter()
            .map(|(node, step)| {
                let in_progress = step.in_progress.used();
                StepUsageView {
                    node: node.clone(),
                    used: step.spent.used().plus(in_progress),
                    in_progress,
                }
            })
            .collect();
        largest_first(&mut steps, |step| step.used);
        steps
    }

    fn models(self) -> Vec<ModelUsageView> {
        let mut models: Vec<_> = self
            .models
            .into_iter()
            .map(|((provider, model_name), row)| {
                let entries = || row.spent.iter().chain(&row.in_progress);
                let in_progress = row.in_progress.used();
                let sources: BTreeSet<_> = entries().map(|entry| entry.cost.source()).collect();
                ModelUsageView {
                    provider,
                    provider_name: row.provider_name,
                    cli: row.cli,
                    model: row.model,
                    model_name,
                    sessions: row.sessions,
                    tokens: row.spent.tokens().plus(row.in_progress.tokens()),
                    used: row.spent.used().plus(in_progress),
                    in_progress,
                    cost_by_kind: cost_by_kind(entries()),
                    sources: sources.into_iter().collect(),
                }
            })
            .collect();
        largest_first(&mut models, |model| model.used);
        models
    }
}

/// What each kind of token of `entries` cost. `None` when one of them has a cost that nobody can
/// split, since the parts would add up to less than what they cost together.
fn cost_by_kind<'a>(entries: impl Iterator<Item = &'a ModelSpend>) -> Option<CostByKind> {
    entries
        .filter(|entry| entry.amount().is_some())
        .map(ModelSpend::by_kind)
        .reduce(|sum, kinds| Some(sum?.plus(kinds?)))
        .flatten()
}

/// Sorts by cost and then by tokens, the largest first. What is equal keeps its order.
fn largest_first<T>(items: &mut [T], used: impl Fn(&T) -> Used) {
    items.sort_by_key(|item| {
        let used = used(item);
        std::cmp::Reverse((used.cost, used.tokens))
    });
}

#[cfg(test)]
mod tests {
    use yunta_domain::model::ExactModel;

    use super::*;
    use yunta_domain::event::{Actor, CapKind, Event, EventBody, TurnAllocation, TurnMetrics};
    use yunta_domain::fold::fold;
    use yunta_domain::id::{AgentName, Seq, StepId, TaskId};
    use yunta_domain::project_limit::LimitPeriod;
    use yunta_domain::spend::{Cost, MeterLevel, Usd, WrittenLimit};

    const FABLE: &str = "claude-fable-5-2";
    const HAIKU: &str = "claude-haiku-5-5";
    const NEON: &str = "gemini-4-neon";

    fn usd(text: &str) -> Usd {
        Usd::parse(text).unwrap()
    }

    fn session(n: u64) -> SessionId {
        SessionId::from_parts(n, 0)
    }

    fn node(path: &str) -> NodePath {
        NodePath::parse(path).unwrap()
    }

    fn limit(cost: &str) -> SpendLimit {
        SpendLimit {
            cost: Some(usd(cost)),
            tokens: None,
        }
    }

    /// What `model` used when its CLI says what it cost and a rate is published for it.
    fn reported(model: &str, tokens: u64, cost: &str) -> ModelSpend {
        ModelSpend {
            model: Some(model.to_string()),
            tokens: TokenTotals {
                uncached_input: tokens,
                ..TokenTotals::default()
            },
            cost: Cost::Reported {
                amount: usd(cost),
                rate: Some(Rate {
                    input: usd("1"),
                    cache_read: usd("1"),
                    cache_write: usd("1"),
                    cache_write_1h: usd("1"),
                    output: usd("1"),
                }),
            },
        }
    }

    fn unpriced(model: Option<&str>, tokens: u64) -> ModelSpend {
        ModelSpend {
            model: model.map(str::to_string),
            cost: Cost::Unpriced,
            ..reported(FABLE, tokens, "1")
        }
    }

    fn spend(entries: impl IntoIterator<Item = ModelSpend>) -> Spend {
        entries.into_iter().collect()
    }

    /// A run with `limits`, as its log leaves it after `bodies`.
    fn run(limits: SpendLimit, bodies: impl IntoIterator<Item = EventBody>) -> RunState {
        let mut state = RunState::default();
        state.config.limits.run = limits;
        for (seq, body) in (1..).zip(bodies) {
            let event = Event {
                run: RunId::example(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body,
            };
            state = fold(state, &event);
        }
        state
    }

    fn opens(n: u64, at: &str, provider: &str, model: &str) -> EventBody {
        EventBody::SessionOpened {
            goes_on_from: None,
            session: session(n),
            task: None,
            node: node(at),
            visit: 1,
            provider: ProviderId::parse(provider).unwrap(),
            model: model.to_string(),
            resume_handle: None,
            model_name: None,
            cli: KnownCli::lookup(provider),
            effort: None,
            review_role: None,
            agent_profile_name: None,
            launch: yunta_domain::launch::SessionLaunch::example(),
        }
    }

    fn starts(n: u64, at: &str, reserved: SpendLimit) -> EventBody {
        EventBody::TurnStarted {
            session: session(n),
            step: StepId::example(),
            carried_messages: Vec::new(),
            allocation: Some(TurnAllocation {
                node: node(at),
                visit: 1,
                task: None,
                role: None,
                implementation: false,
                reserved,
            }),
        }
    }

    fn ends(n: u64, billing: Option<Billing>, spent: Spend) -> EventBody {
        EventBody::TurnFinished {
            session: session(n),
            spent,
            stop_reason: "end_turn".to_string(),
            metrics: Some(TurnMetrics {
                billing,
                ..TurnMetrics::default()
            }),
        }
    }

    fn view(state: &RunState, live: &BTreeMap<SessionId, Spend>) -> UsageView {
        UsageView::of(state, live, SpendLimit::NONE)
    }

    /// Two providers, one of them with no price. A turn of the first is open, and one of the second
    /// lost its CLI after it said a part of what it used.
    fn two_providers() -> (RunState, BTreeMap<SessionId, Spend>) {
        let plan = Some(Billing::Plan);
        let state = run(
            limit("$25"),
            [
                opens(1, "build", "claude", FABLE),
                ends(
                    1,
                    plan,
                    spend([
                        reported(FABLE, 1_000_000, "11.19"),
                        reported(HAIKU, 500, "0.01"),
                    ]),
                ),
                starts(1, "build", limit("$8")),
                opens(2, "review", "antigravity", NEON),
                ends(2, plan, spend([unpriced(Some(NEON), 4_000_000)])),
                starts(2, "review", SpendLimit::NONE),
                EventBody::TurnFinished {
                    session: session(2),
                    spent: spend([unpriced(Some(NEON), 100_000)]),
                    stop_reason: "lost".to_string(),
                    metrics: Some(TurnMetrics {
                        start: Some(6),
                        unsettled: true,
                        ..TurnMetrics::default()
                    }),
                },
                EventBody::SessionLost {
                    session: session(2),
                    cause: "its CLI ended".to_string(),
                    refusal: None,
                },
            ],
        );
        let live = BTreeMap::from([(session(1), spend([reported(FABLE, 600_000, "5.56")]))]);
        (state, live)
    }

    #[test]
    fn a_turn_nobody_heard_yet_keeps_what_the_log_says_of_it() {
        let (state, mut live) = two_providers();
        let tokens = |live: &_| view(&state, live).meter.unwrap().in_progress.tokens;
        let heard = tokens(&live);
        live.insert(session(2), Spend::default());
        assert_eq!(tokens(&live), heard + 100_000);
    }

    #[test]
    fn a_run_says_what_it_used_by_provider_and_step_with_what_is_in_progress() {
        let (state, live) = two_providers();
        let usage = view(&state, &live);

        let meter = usage.meter.clone().unwrap();
        assert_eq!(meter.amount, "at least $16.76 of $25");
        assert_eq!(meter.aside.as_deref(), Some("+ 4.10M tokens"));
        assert_eq!(meter.in_progress.cost, usd("5.56"));
        assert_eq!(meter.reserved.cost, usd("2.44"), "of the 8 it set aside");
        assert!(meter.at_least, "a turn never said what it used in all");
        assert_eq!(usage.billing, Some(Billing::Plan));

        let models: Vec<_> = usage
            .models
            .iter()
            .map(|model| {
                (
                    model.provider_name.as_str(),
                    model.model_name.as_str(),
                    model.used.cost,
                    model.used.tokens,
                    model.in_progress.tokens,
                )
            })
            .collect();
        assert_eq!(
            models,
            [
                ("Claude Code", "Fable 5.2", usd("16.75"), 1_600_000, 600_000),
                ("Claude Code", "Haiku 5.5", usd("0.01"), 500, 0),
                ("Antigravity", "Gemini 4 Neon", Usd::ZERO, 4_100_000, 0),
            ]
        );
        let [fable, _, neon] = usage.models.as_slice() else {
            panic!("three models");
        };
        assert_eq!(fable.sessions, 1);
        assert_eq!(fable.sources, [CostSource::Reported]);
        assert_eq!(fable.cost_by_kind.unwrap().total(), usd("16.75"));
        assert_eq!(neon.sources, [CostSource::Unpriced]);
        assert_eq!(neon.cost_by_kind, None);

        let steps: Vec<_> = usage
            .steps
            .iter()
            .map(|step| (step.node.as_str(), step.used.cost, step.in_progress.cost))
            .collect();
        assert_eq!(
            steps,
            [
                ("build", usd("16.76"), usd("5.56")),
                ("review", Usd::ZERO, Usd::ZERO),
            ]
        );
        assert_eq!(
            usage.cost_in_words().as_deref(),
            Some(
                "at least $16.76 and 4.10M tokens with no price, \
                 Claude Code $16.76 and Antigravity 4.10M tokens"
            )
        );
    }

    #[test]
    fn a_run_with_hidden_prices_says_tokens_and_how_close_it_is_to_its_limit() {
        let (state, live) = two_providers();
        let usage = view(&state, &live).without_prices();
        let wire = serde_json::to_string(&usage).unwrap();
        assert!(!wire.contains('$'), "{wire}");

        let meter = usage.meter.unwrap();
        assert_eq!(meter.amount, "at least 67% of its limit");
        assert_eq!(meter.limit, SpendLimit::NONE);
        assert_eq!(usage.billing, None);
        let models: Vec<_> = usage
            .models
            .iter()
            .map(|model| {
                (
                    model.model_name.as_str(),
                    model.used.cost,
                    model.used.tokens,
                )
            })
            .collect();
        assert_eq!(
            models,
            [
                ("Gemini 4 Neon", Usd::ZERO, 4_100_000),
                ("Fable 5.2", Usd::ZERO, 1_600_000),
                ("Haiku 5.5", Usd::ZERO, 500),
            ],
            "by tokens, since the order by cost says which one costs more"
        );
        assert!(usage.models.iter().all(|model| model.cost_by_kind.is_none()
            && model.sources.is_empty()
            && model.used.unpriced_tokens == model.used.tokens));
        assert_eq!(usage.steps[0].node.as_str(), "review");
    }

    #[test]
    fn a_turn_is_in_progress_while_somebody_watches_it() {
        let turn = [
            opens(1, "build", "claude", FABLE),
            starts(1, "build", limit("$8")),
        ];
        let nobody = BTreeMap::new();
        let live = BTreeMap::from([(session(1), spend([reported(FABLE, 10, "3")]))]);

        let working = run(SpendLimit::NONE, turn.clone());
        assert_eq!(view(&working, &nobody).meter, None, "it said nothing yet");
        let meter = view(&working, &live).meter.unwrap();
        assert_eq!(
            (meter.spent.cost, meter.in_progress.cost),
            (Usd::ZERO, usd("3"))
        );
        assert!(!meter.at_least);

        let mut stopped = working.clone();
        stopped.status = RunStatus::Stopped;
        let meter = view(&stopped, &live).meter.unwrap();
        assert_eq!(
            (meter.spent.cost, meter.in_progress.cost),
            (usd("3"), Usd::ZERO)
        );
        assert_eq!(
            meter.reserved.cost,
            usd("5"),
            "it can settle above what it said"
        );
        assert!(meter.at_least);

        let mut finished = working;
        finished.status = RunStatus::Finished;
        let meter = view(&finished, &live).meter.unwrap();
        assert!(meter.reserved.is_zero(), "nothing else will be used");
        assert_eq!(meter.bar, None);
    }

    #[test]
    fn a_grant_and_an_organization_are_part_of_the_limit() {
        let state = run(
            limit("$25"),
            [EventBody::GrantRecorded {
                cap: CapKind::Cost,
                amount: usd("7").micros(),
                node: None,
            }],
        );
        let none = BTreeMap::new();
        let usage = view(&state, &none);
        assert_eq!(usage.meter.unwrap().limit, limit("$32"));
        assert_eq!(usage.granted, limit("$7"));

        let usage = UsageView::of(&state, &none, limit("$30"));
        assert_eq!(usage.meter.unwrap().limit, limit("$30"));
        assert_eq!(
            usage.granted,
            limit("$5"),
            "the organization takes in only a part of it"
        );
        let usage = UsageView::of(&state, &none, limit("$20"));
        assert_eq!(usage.meter.unwrap().limit, limit("$20"));
        assert_eq!(usage.granted, SpendLimit::NONE);
    }

    #[test]
    fn who_pays_is_said_only_when_every_turn_agrees() {
        let turns = |billings: &[(u64, &str, Option<Billing>)]| {
            let bodies = billings.iter().flat_map(|(n, provider, billing)| {
                let spent = spend([reported(FABLE, 10, "1")]);
                [
                    opens(*n, "build", provider, FABLE),
                    ends(*n, *billing, spent),
                ]
            });
            run(SpendLimit::NONE, bodies.collect::<Vec<_>>())
        };
        let nobody = BTreeMap::new();
        let (plan, key) = (Some(Billing::Plan), Some(Billing::ApiKey));
        for (billings, said) in [
            (vec![(1, "claude", plan), (2, "codex", plan)], plan),
            (vec![(1, "claude", key)], key),
            (vec![(1, "claude", plan), (2, "codex", key)], None),
            (vec![(1, "claude", plan), (2, "codex", None)], None),
        ] {
            assert_eq!(
                view(&turns(&billings), &nobody).billing,
                said,
                "{billings:?}"
            );
        }

        // A turn says who pays when it ends, so an open one counts as the others of its provider.
        let state = turns(&[(1, "claude", plan)]);
        let live = |n| BTreeMap::from([(session(n), spend([reported(FABLE, 10, "1")]))]);
        assert_eq!(view(&state, &live(1)).billing, plan);
        let state = run(SpendLimit::NONE, [opens(1, "build", "claude", FABLE)]);
        assert_eq!(view(&state, &live(1)).billing, None);
    }

    #[test]
    fn a_model_with_no_name_takes_its_sessions_and_a_session_with_no_origin_counts_in_the_total() {
        let state = run(
            SpendLimit::NONE,
            [
                opens(1, "build", "claude", FABLE),
                ends(1, None, spend([unpriced(None, 100)])),
                opens(2, "build", "codex", "auto"),
                ends(2, None, spend([unpriced(None, 20)])),
                ends(3, None, spend([unpriced(Some(FABLE), 3)])),
            ],
        );
        let usage = view(&state, &BTreeMap::new());
        assert_eq!(usage.meter.unwrap().amount, "123 tokens");
        let names: Vec<_> = usage
            .models
            .iter()
            .map(|model| (model.model_name.as_str(), model.model.as_deref()))
            .collect();
        assert_eq!(names, [("Fable 5.2", Some(FABLE)), (UNKNOWN_MODEL, None)]);
        assert_eq!(usage.steps.len(), 1);
    }

    #[test]
    fn two_dates_of_one_version_are_one_row_that_names_neither() {
        let state = run(
            SpendLimit::NONE,
            [
                opens(1, "build", "codex", "gpt-6.2-sol-20261226"),
                ends(
                    1,
                    None,
                    spend([
                        reported("gpt-6.2-sol-20261226", 10, "1"),
                        reported("gpt-6.2-sol-20261227", 20, "4"),
                    ]),
                ),
            ],
        );
        let models = view(&state, &BTreeMap::new()).models;
        let [row] = models.as_slice() else {
            panic!("{models:?}");
        };
        assert_eq!(
            (row.model_name.as_str(), &row.model),
            ("GPT 6.2 Sol", &None)
        );
        assert_eq!(
            (row.used.cost, row.used.tokens, row.sessions),
            (usd("5"), 30, 1)
        );
    }

    #[test]
    fn a_split_by_kind_is_absent_when_a_part_of_the_cost_has_none() {
        let mut alone = reported(FABLE, 10, "2");
        alone.cost = Cost::Reported {
            amount: usd("2"),
            rate: None,
        };
        let of = |entries: Vec<ModelSpend>| {
            let state = run(
                SpendLimit::NONE,
                [
                    opens(1, "build", "claude", FABLE),
                    ends(1, None, spend(entries)),
                ],
            );
            view(&state, &BTreeMap::new()).models.remove(0)
        };
        let split = reported(FABLE, 10, "1");
        assert_eq!(of(vec![split.clone(), alone]).cost_by_kind, None);
        let model = of(vec![split, unpriced(Some(FABLE), 10)]);
        assert_eq!(model.cost_by_kind.unwrap().total(), usd("1"));
        assert_eq!(model.sources, [CostSource::Reported, CostSource::Unpriced]);
    }

    #[test]
    fn a_session_is_measured_against_its_own_limit() {
        let state = run(
            limit("$25"),
            [
                opens(1, "sort", "claude", FABLE),
                ends(1, None, spend([reported(FABLE, 10, "0.30")])),
                starts(1, "sort", limit("$0.50")),
            ],
        );
        let own = limit("$0.50");
        let live = spend([reported(FABLE, 10, "0.12")]);
        let meter = Meter::read(session_metered(&state, &session(1), Some(&live), own)).unwrap();
        assert_eq!(meter.amount, "$0.42 of $0.50");
        assert_eq!(meter.level, MeterLevel::Near);
        assert_eq!(meter.in_progress.cost, usd("0.12"));
        assert!(meter.reserved.is_zero());

        let mut closed = state;
        closed.allocations.clear();
        closed.active_sessions.clear();
        let meter = Meter::read(session_metered(&closed, &session(1), None, own)).unwrap();
        assert_eq!(meter.amount, "$0.30");
        assert_eq!(meter.bar, None, "nothing else will be used");
        assert_eq!(
            Meter::read(session_metered(&closed, &session(9), None, own)),
            None
        );
    }

    #[test]
    fn the_sessions_of_a_step_cost_what_ended_and_what_is_open() {
        let (state, live) = two_providers();
        let cost = |sessions: &[SessionId]| sessions_cost(&state, sessions, &live);
        assert_eq!(cost(&[session(1)]).as_deref(), Some("$16.76"));
        assert_eq!(
            cost(&[session(2)]).as_deref(),
            Some("at least 4.10M tokens, no price")
        );
        assert_eq!(cost(&[session(9)]), None);

        // Two halves of a millionth are one, however many sessions they come from.
        let of_half_a_millionth = || {
            let rate = Rate {
                input: usd("0.49995"),
                ..Rate::default()
            };
            spend([ModelSpend {
                model: Some(HAIKU.to_owned()),
                tokens: TokenTotals {
                    uncached_input: 10_000,
                    ..TokenTotals::default()
                },
                cost: Cost::Published { rate },
            }])
        };
        let state = run(
            SpendLimit::NONE,
            [
                opens(1, "build", "claude", HAIKU),
                opens(2, "build", "claude", HAIKU),
                ends(1, None, of_half_a_millionth()),
                ends(2, None, of_half_a_millionth()),
            ],
        );
        let step = sessions_cost(&state, &[session(1), session(2)], &BTreeMap::new());
        assert_eq!(step.as_deref(), Some("<$0.01"), "0.009999, and not 0.01");
        assert_eq!(state.spent().used().cost, usd("0.009999"));
    }

    #[test]
    fn a_run_starts_with_one_limit_and_says_who_set_each_measure() {
        use LimitOrigin::{Configuration, Organization, Person, Workflow};
        let chosen = |cost: Option<&str>, tokens: Option<&str>| {
            let written = WrittenLimit {
                cost: cost.map(str::to_string),
                tokens: tokens.map(str::to_string),
            };
            written.read().unwrap()
        };
        let both = |cost, tokens| SpendLimit {
            tokens: Some(tokens),
            ..limit(cost)
        };
        let configuration = both("$25", 40);
        let workflow = both("$30", 20);
        for (person, organization, starts_with, origins) in [
            (
                chosen(None, None),
                SpendLimit::NONE,
                both("$25", 20),
                vec![(Measure::Cost, Configuration), (Measure::Tokens, Workflow)],
            ),
            (
                chosen(Some("$90"), None),
                SpendLimit::NONE,
                both("$90", 20),
                vec![(Measure::Cost, Person), (Measure::Tokens, Workflow)],
            ),
            (
                chosen(Some("$90"), Some("none")),
                limit("$50"),
                limit("$50"),
                vec![(Measure::Cost, Organization), (Measure::Tokens, Person)],
            ),
            (
                chosen(Some("none"), Some("none")),
                both("$50", 30),
                both("$50", 30),
                vec![
                    (Measure::Cost, Organization),
                    (Measure::Tokens, Organization),
                ],
            ),
        ] {
            assert_eq!(
                LimitOrigin::settle(configuration, workflow, &person, organization),
                (starts_with, origins.into_iter().collect())
            );
        }
        let nobody = SpendLimit::NONE;
        assert_eq!(
            LimitOrigin::settle(nobody, nobody, &ChosenLimit::default(), nobody),
            (nobody, BTreeMap::new())
        );
    }

    /// A run that builds a plan, whose first steps ran in the sessions of `spent`.
    fn building(limits: SpendLimit, spent: &[(&str, ModelSpend)]) -> RunState {
        let bodies = (1..).zip(spent).flat_map(|(n, (task, spent))| {
            let mut opened = opens(n, "build", "claude", FABLE);
            if let EventBody::SessionOpened { task: of, .. } = &mut opened {
                *of = Some(TaskId::parse(task).unwrap());
            }
            [opened, ends(n, None, spend([spent.clone()]))]
        });
        run(limits, bodies.collect::<Vec<_>>())
    }

    fn plan_of(steps: &[&str]) -> PlanDocument {
        let step = |id: &&str| serde_json::json!({ "id": id, "title": id, "does": id, "takes": "5m", "scope": [], "criteria": [] });
        let steps: Vec<_> = steps.iter().map(step).collect();
        serde_json::from_value(serde_json::json!({
            "claim": "It is built", "why": { "reason": "Somebody asked", "from": ["The request"] },
            "steps": steps, "limits": { "same": [] }, "sources": { "read": ["The request"] },
        }))
        .unwrap()
    }

    /// What is said of `plan` with every step of it to do and nobody at work.
    fn fits(state: &RunState, plan: &PlanDocument) -> Option<PlanFitView> {
        fits_without(state, plan, &[])
    }

    fn fits_without(
        state: &RunState,
        plan: &PlanDocument,
        left_out: &[&str],
    ) -> Option<PlanFitView> {
        let left_out = left_out.iter().map(|id| TaskId::parse(*id).unwrap());
        let (nobody, build) = (BTreeMap::new(), node("build"));
        let left_out = left_out.collect();
        PlanFitView::of(state, &nobody, SpendLimit::NONE, &build, plan, &left_out)
    }

    #[test]
    fn a_plan_that_may_not_fit_is_estimated_by_what_its_tasks_used_on_average() {
        let six = plan_of(&["a", "b", "c", "d", "e", "f"]);
        let started = [
            ("a", reported(FABLE, 1_000_000, "2.60")),
            ("b", reported(FABLE, 2_000_000, "3")),
        ];
        let state = building(limit("$15"), &started);
        let short = fits(&state, &six).unwrap();
        assert_eq!(
            short.line,
            "$9.40 left. At the average so far, the 4 steps that did not start may use about $11.20."
        );
        assert_eq!((short.expected, short.steps), (usd("11.20").micros(), 4));
        assert_eq!(short.meter.amount, "$5.60 of $15");

        assert_eq!(fits(&state, &plan_of(&["a", "b", "c"])), None, "it fits");
        assert_eq!(fits(&state, &plan_of(&["a", "b"])), None, "all started");
        assert_eq!(fits(&building(limit("$15"), &[]), &six), None, "none did");
        assert_eq!(fits(&building(SpendLimit::NONE, &started), &six), None);

        let mut two_by_somebody_else = six.clone();
        for step in &mut two_by_somebody_else.steps[4..] {
            step.who = Some("The clinic".into());
        }
        assert_eq!(fits(&state, &two_by_somebody_else), None, "it fits");
        assert_eq!(fits_without(&state, &six, &["e", "f"]), None, "it fits");

        for (cost, start) in [
            ("$5.60", "Nothing left. At"),
            ("$5", "$0.60 over the limit. At"),
        ] {
            let line = fits(&building(limit(cost), &started), &six).unwrap().line;
            assert!(line.starts_with(start), "{line}");
        }

        // What the plan leaves to what comes after it is not its own to use.
        let mut leaves = state.clone();
        leaves.config.limits.downstream = limit("$4");
        let short = fits(&leaves, &plan_of(&["a", "b", "c", "d"])).unwrap();
        assert_eq!(
            short.line,
            "$5.40 left for the plan. At the average so far, the 2 steps that did not start may \
             use about $5.60."
        );
        assert_eq!(fits(&leaves, &plan_of(&["a", "b", "c"])), None, "it fits");

        // The organization's limit holds as the run's does, and a turn under way uses up some of it.
        let live = BTreeMap::from([(session(2), spend([reported(FABLE, 10, "1.40")]))]);
        let short = PlanFitView::of(
            &state,
            &live,
            limit("$8"),
            &node("build"),
            &plan_of(&["a", "b", "c"]),
            &BTreeSet::new(),
        );
        assert_eq!(
            short.unwrap().line,
            "$1 left. At the average so far, the step that did not start may use about $3.50."
        );
    }

    #[test]
    fn a_plan_that_fits_in_neither_limit_is_told_by_the_one_that_falls_shorter() {
        let limits = SpendLimit {
            tokens: Some(4_000_000),
            ..limit("$15")
        };
        let started = [
            ("a", reported(FABLE, 1_000_000, "2.60")),
            ("b", reported(FABLE, 2_000_000, "3")),
        ];
        let state = building(limits, &started);
        let six = plan_of(&["a", "b", "c", "d", "e", "f"]);
        let short = fits(&state, &six).unwrap();
        assert_eq!(
            short.line,
            "1.00M left. At the average so far, the 4 steps that did not start may use about \
             6.00M tokens."
        );
        assert_eq!(short.meter.measure, Measure::Tokens);
        assert_eq!(short.clone().without_prices().line, short.line);
        assert_eq!(short.without_prices().expected, 6_000_000);
    }

    #[test]
    fn a_plan_that_may_not_fit_says_no_amount_to_who_may_not_see_prices() {
        let started = [("a", reported(FABLE, 10, "10"))];
        let state = building(limit("$15"), &started);
        let short = fits(&state, &plan_of(&["a", "b"]));
        let hidden = short.unwrap().without_prices();
        assert_eq!(
            hidden.line,
            "At the average so far, the step that did not start may use more than what is left."
        );
        assert_eq!(hidden.meter.amount, "66% of its limit");
        let bar = hidden.meter.bar.unwrap();
        assert_eq!((bar.spent, hidden.expected, bar.limit), (66, 67, 100));
    }

    #[test]
    fn several_runs_add_up_with_no_limit() {
        let (first, _) = two_providers();
        let second = run(
            limit("$1"),
            [
                opens(4, "build", "claude", HAIKU),
                ends(4, None, spend([reported(HAIKU, 10, "0.24")])),
            ],
        );
        let stats = StatsView::of([&first, &second], 60_000);
        assert_eq!((stats.runs, stats.sessions, stats.wall_ms), (2, 3, 60_000));
        assert_eq!(stats.meter.as_ref().unwrap().amount, "at least $11.44");
        let haiku = &stats.models[1];
        assert_eq!((haiku.sessions, haiku.used.cost), (2, usd("0.25")));
        let wire = serde_json::to_string(&stats.without_prices()).unwrap();
        assert!(!wire.contains('$'), "{wire}");
        assert_eq!(StatsView::of([], 0), StatsView::default());
    }

    #[test]
    fn a_plan_that_is_nearly_used_is_told_when_it_limits_a_model_of_the_run() {
        use crate::views::{ExecutionAgentProfile, ExecutionSeat, ExecutionStep};
        let claude = ProviderId::parse("claude").unwrap();
        let agent_profile = |name: &str, model: Option<&str>| ExecutionAgentProfile {
            workflow_role: None,
            name: AgentName::parse(name).unwrap(),
            icon: None,
            provider: claude.clone(),
            rule: name.to_string(),
            model: model.map(|id| ExactModel {
                provider: claude.clone(),
                cli: Some(KnownCli::Claude),
                id: id.to_string(),
                name: id.to_string(),
                effort: None,
            }),
            effort: None,
            fallback: Vec::new(),
            blocked: BTreeMap::new(),
        };
        let plan = |agent_profile_name: &str| ExecutionPlan {
            steps: vec![ExecutionStep {
                path: node("build"),
                seats: vec![ExecutionSeat {
                    binding: None,
                    role: AgentName::parse(agent_profile_name).unwrap(),
                    agent_profile: AgentName::parse(agent_profile_name).unwrap(),
                    picked: None,
                }],
                distinct: None,
                loads: yunta_domain::config::LoadsPolicy::default(),
            }],
            agent_profiles: vec![
                agent_profile("fable", Some(FABLE)),
                agent_profile("haiku", Some(HAIKU)),
                agent_profile("unknown", None),
            ],
            ..ExecutionPlan::default()
        };
        let window = |name: &str, models: &[&str], used_percent| QuotaWindow {
            id: name.to_string(),
            name: name.to_string(),
            models: models.iter().map(ToString::to_string).collect(),
            used_percent,
            resets_at: Some(Timestamp::from_millis(100)),
        };
        let quotas = ProviderQuotasView {
            providers: vec![ProviderQuotaView {
                provider: claude.clone(),
                provider_name: "Claude Code".to_string(),
                cli: Some(KnownCli::Claude),
                billing: Some(Billing::Plan),
                windows: vec![
                    window("5 hours", &[], 79),
                    window("Week", &[], 80),
                    window("Week, Fable", &["fable"], 84),
                ],
                read_at: Some(Timestamp::from_millis(1)),
                note: None,
                not_installed: false,
            }],
        };
        let told = |agent_profile: &str, now| -> Vec<String> {
            LowQuotaView::of_plan(&plan(agent_profile), &quotas, Timestamp::from_millis(now))
                .into_iter()
                .map(|low| low.window.name)
                .collect()
        };
        assert_eq!(told("fable", 99), ["Week", "Week, Fable"]);
        assert_eq!(told("haiku", 99), ["Week"]);
        assert_eq!(told("unknown", 99), ["Week"]);
        assert!(told("fable", 100).is_empty(), "it started again");
    }

    /// `cap` at `used` of `allowed`, in dollars, with what the turn that could not start wanted.
    fn reached(cap: CapKind, used: &str, allowed: &str, wanted: Option<&str>) -> LimitReachedView {
        let micros = |text: &str| usd(text).micros();
        let stop = LimitStop {
            wanted: wanted.map(micros),
            ..LimitStop::at(cap, micros(used), micros(allowed))
        };
        let meter = Meter::read(Metered {
            spent: Used {
                cost: usd(used),
                ..Used::default()
            },
            limit: limit(allowed),
            ..Metered::default()
        });
        LimitReachedView::of_run(&node("sort"), &stop, meter)
    }

    #[test]
    fn a_limit_that_was_reached_says_whose_it_is_and_what_makes_room() {
        use CapKind::{Cost, SessionCost};
        let of_run = |given| LimitRoom::Grant {
            cap: Cost,
            node: None,
            given,
        };
        let of_sort = |given| LimitRoom::Grant {
            cap: SessionCost,
            node: Some(node("sort")),
            given,
        };
        for (view, says, room) in [
            (
                reached(Cost, "$26.45", "$25", None),
                "The run reached its limit: $26.45, over the run's limit of $25",
                of_run(false),
            ),
            (
                reached(Cost, "$26.45", "$32", None),
                "The run reached its limit: $26.45 used of the run's $32",
                of_run(true),
            ),
            (
                reached(SessionCost, "$0.42", "$0.50", Some("$0.30")),
                "sort reached its limit: $0.42 used of the $0.50 one session may use, and the next \
                 session sets aside $0.30",
                of_sort(false),
            ),
            (
                reached(SessionCost, "$0.42", "$0.80", Some("$0.30")),
                "sort reached its limit: $0.42 used of the $0.80 one session may use, and the next \
                 session sets aside $0.30",
                of_sort(true),
            ),
        ] {
            assert_eq!(view.in_a_line(), says);
            assert_eq!(view.room, room, "{says}");
        }
    }

    #[test]
    fn who_may_not_see_prices_reads_a_reached_limit_with_no_dollars() {
        let of_project = ProjectLimit::reached(
            LimitPeriod::Day,
            Used {
                cost: usd("$50.20"),
                ..Used::default()
            },
            limit("$50"),
            Timestamp::from_millis(9),
        );
        for (view, says) in [
            (
                reached(CapKind::Cost, "$26.45", "$25", None),
                "The run reached its limit: 105% of the run's limit",
            ),
            (
                LimitReachedView::of_project(&of_project.unwrap()),
                "The project reached its daily limit: 100% of the project's limit for a day",
            ),
        ] {
            assert!(serde_json::to_string(&view).unwrap().contains('$'));
            let hidden = view.clone().without_prices();
            assert_eq!(hidden.in_a_line(), says);
            assert_eq!(hidden.room, view.room);
            assert!(!serde_json::to_string(&hidden).unwrap().contains('$'));
        }
    }
}
