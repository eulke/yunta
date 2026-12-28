//! What the runs of the preview used, with one run for each thing a meter says.
//!
//! A real run of the recording used cents and has no limit. Here some of them used what a long day
//! does: each session gets an amount, and what its step, its model and the run come to is added up
//! from there and worded by [`Meter::read`], as in a daemon.

use std::collections::BTreeMap;

use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::event::{CapKind, DecisionKind, LimitStop, RunStatus, StopReason};
use yunta_domain::grant::{at_cap, cap_question, GrantProposal};
use yunta_domain::id::{NodePath, OptionId, ProviderId, SessionId, Timestamp};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{
    Billing, CostByKind, CostSource, Measure, Prices, Rate, SpendLimit, TokenTotals, Usd, Used,
};
use yunta_protocol::methods::{PolicyStatusView, ProjectUsageView};
use yunta_protocol::thread::ThreadEntryBody;
use yunta_protocol::usage::{
    LimitReachedView, ModelPriceView, ModelUsageView, PlanFitView, ProviderPricesView,
    ProviderQuotaView, ProviderQuotasView, StepUsageView, UsageView,
};
use yunta_protocol::views::{DecisionView, GrantProposalView, RunView, SessionView, WrittenAmount};

use super::new_run::PROJECT;
use super::run_window::RecordedRun;

/// An hour, for the times a plan and a limit start again at.
const HOUR_MS: i64 = 60 * 60 * 1000;

/// What one session used so far, in cents.
#[derive(Clone, Copy)]
enum Cents {
    /// By turns that ended.
    Spent(u64),
    /// By a turn that goes on.
    Open(u64),
}

/// What people pay for what the sessions of an example use.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Priced {
    All,
    /// Nobody publishes a price for the last model.
    ButTheLast,
    Nothing,
}

/// What an example shows, over one state of the recording.
#[derive(Clone, Copy)]
pub(super) struct Example {
    pub(super) state: &'static str,
    /// The recorded state it is.
    pub(super) of: &'static str,
    cents: &'static [Cents],
    limit: SpendLimit,
    priced: Priced,
    /// What it shows besides the amounts.
    also: fn(&mut RecordedRun, i64),
}

const NEAR: &[Cents] = {
    use Cents::{Open, Spent};
    &[
        Spent(310),
        Spent(142),
        Spent(228),
        Spent(137),
        Spent(858),
        Open(391),
        Spent(60),
        Open(105),
    ]
};

const FAR: &[Cents] = {
    use Cents::{Open, Spent};
    &[
        Spent(120),
        Spent(66),
        Spent(94),
        Spent(58),
        Spent(310),
        Open(171),
        Spent(41),
        Open(80),
    ]
};

const ALL_ENDED: &[Cents] = {
    use Cents::Spent;
    &[
        Spent(302),
        Spent(166),
        Spent(231),
        Spent(118),
        Spent(585),
        Spent(612),
        Spent(276),
        Spent(214),
        Spent(141),
    ]
};

pub(super) const fn dollars(cost: u64) -> SpendLimit {
    SpendLimit {
        cost: Some(Usd::from_micros(cost * 1_000_000)),
        tokens: None,
    }
}

const fn tokens(tokens: u64) -> SpendLimit {
    SpendLimit {
        cost: None,
        tokens: Some(tokens),
    }
}

fn nothing_else(_: &mut RecordedRun, _: i64) {}

/// The examples that wait in the Inbox from the start: a run at its own limit, which a person can
/// raise, and one at the limit of its project, which starts again by the clock.
pub(super) const AT_A_LIMIT: [&str; 2] =
    ["usage_at_its_limit", "usage_at_the_limit_of_its_project"];

pub(super) const EXAMPLES: [Example; 11] = [
    Example {
        state: "usage_near_its_limit",
        of: "building",
        cents: NEAR,
        limit: dollars(25),
        priced: Priced::All,
        also: against_their_own_limit,
    },
    Example {
        state: "usage_far_from_its_limit",
        of: "building",
        cents: FAR,
        limit: SpendLimit {
            cost: Some(Usd::from_micros(32_000_000)),
            tokens: Some(40_000_000),
        },
        priced: Priced::All,
        also: raised_and_reserved,
    },
    Example {
        state: "usage_past_its_limit",
        of: "building",
        cents: NEAR,
        limit: tokens(10_000_000),
        priced: Priced::All,
        also: nothing_else,
    },
    Example {
        state: "usage_with_no_limit",
        of: "building",
        cents: FAR,
        limit: SpendLimit::NONE,
        priced: Priced::All,
        also: one_did_not_say,
    },
    Example {
        state: "usage_with_no_price",
        of: "building",
        cents: FAR,
        limit: SpendLimit::NONE,
        priced: Priced::Nothing,
        also: nothing_else,
    },
    Example {
        state: "usage_priced_in_part",
        of: "building",
        cents: NEAR,
        limit: dollars(40),
        priced: Priced::ButTheLast,
        also: nothing_else,
    },
    Example {
        state: "usage_for_who_sees_no_prices",
        of: "building",
        cents: NEAR,
        limit: dollars(25),
        priced: Priced::All,
        also: prices_are_not_shown,
    },
    Example {
        state: "usage_at_its_limit",
        of: "checks_failed",
        cents: ALL_ENDED,
        limit: dollars(25),
        priced: Priced::All,
        also: asks_for_an_amount,
    },
    Example {
        state: "usage_of_a_plan_that_may_not_fit",
        of: "plan_gate",
        cents: &[Cents::Spent(1_160), Cents::Spent(400)],
        limit: dollars(25),
        priced: Priced::All,
        also: may_not_fit,
    },
    Example {
        state: "usage_at_the_limit_of_its_project",
        of: "stopped",
        cents: &[Cents::Spent(910)],
        limit: dollars(25),
        priced: Priced::All,
        also: stopped_by_its_project,
    },
    Example {
        state: "usage_once_it_ended",
        of: "delivered",
        cents: ALL_ENDED,
        limit: dollars(35),
        priced: Priced::All,
        also: nothing_else,
    },
];

impl Example {
    /// `held` as this example, at `now`.
    pub(super) fn tell(self, mut held: RecordedRun, now: i64) -> RecordedRun {
        held.state = self.state.to_owned();
        let last = held.run.sessions.len().saturating_sub(1);
        for (at, session) in held.run.sessions.iter_mut().enumerate() {
            let cents = self.cents.get(at).copied().unwrap_or(Cents::Spent(0));
            let priced = match self.priced {
                Priced::All => true,
                Priced::ButTheLast => at < last,
                Priced::Nothing => false,
            };
            uses(session, cents, priced);
        }
        held.run.usage = added_up(&held.run, self.limit);
        costs(&mut held);
        (self.also)(&mut held, now);
        held
    }
}

/// What `cents` buy of a model: most of what it reads comes from its cache, and most of what it
/// costs is what it writes.
const fn tokens_for(cents: u64) -> TokenTotals {
    TokenTotals {
        uncached_input: cents * 62,
        cache_write: cents * 608,
        cache_write_1h: 0,
        cache_read: cents * 5_000,
        output: cents * 136,
    }
}

const fn cost_of(cents: u64) -> CostByKind {
    CostByKind {
        input: Usd::from_micros(cents * 310),
        cache_read: Usd::from_micros(cents * 2_490),
        cache_write: Usd::from_micros(cents * 3_800),
        output: Usd::from_micros(cents * 3_400),
    }
}

fn used(tokens: TokenTotals, cents: u64, priced: bool) -> Used {
    let all = tokens.total();
    if priced {
        return Used {
            cost: cost_of(cents).total(),
            tokens: all,
            unpriced_tokens: 0,
        };
    }
    Used {
        cost: Usd::ZERO,
        tokens: all,
        unpriced_tokens: all,
    }
}

fn uses(session: &mut SessionView, cents: Cents, priced: bool) {
    let (spent, open) = match cents {
        Cents::Spent(cents) => (cents, 0),
        Cents::Open(cents) => (0, cents),
    };
    let tokens = tokens_for(spent.saturating_add(open));
    let mut accounting = session.accounting.take().unwrap_or_default();
    accounting.uncertain = false;
    accounting.tokens = tokens;
    accounting.turns = accounting.turns.max(1);
    accounting.meter = Meter::read(Metered {
        spent: used(tokens_for(spent), spent, priced),
        in_progress: used(tokens_for(open), open, priced),
        ..Metered::default()
    });
    session.accounting = Some(accounting);
}

/// What `session` used, by turns that ended and by the one that goes on.
fn amounts(session: &SessionView) -> (Used, Used) {
    let meter = session.accounting.as_ref().and_then(|it| it.meter.as_ref());
    meter.map_or_else(Default::default, |it| (it.spent, it.in_progress))
}

/// What the sessions of `run` come to, against `limit`.
fn added_up(run: &RunView, limit: SpendLimit) -> UsageView {
    let mut models: Vec<ModelUsageView> = Vec::new();
    let mut steps: BTreeMap<NodePath, StepUsageView> = BTreeMap::new();
    let (mut spent, mut open) = (Used::default(), Used::default());
    for session in &run.sessions {
        let (ended, goes_on) = amounts(session);
        let all = ended.plus(goes_on);
        (spent, open) = (spent.plus(ended), open.plus(goes_on));
        let step = steps.entry(session.node.clone());
        let step = step.or_insert_with(|| StepUsageView {
            node: session.node.clone(),
            used: Used::default(),
            in_progress: Used::default(),
        });
        step.used = step.used.plus(all);
        step.in_progress = step.in_progress.plus(goes_on);

        let is_it = |it: &ModelUsageView| {
            it.provider == session.provider && it.model_name == session.model_name
        };
        let at = models.iter().position(is_it).unwrap_or_else(|| {
            models.push(of_its_model(session));
            models.len() - 1
        });
        let tokens = session.accounting.as_ref().map(|it| it.tokens);
        if let Some(model) = models.get_mut(at) {
            model.sessions += 1;
            model.tokens = model.tokens.plus(tokens.unwrap_or_default());
            model.used = model.used.plus(all);
            model.in_progress = model.in_progress.plus(goes_on);
        }
    }
    for model in &mut models {
        if model.used.cost.is_zero() {
            model.sources = vec![CostSource::Unpriced];
        } else {
            let cents = model.used.cost.micros() / Usd::CENT.micros();
            model.cost_by_kind = (model.used.unpriced_tokens == 0).then(|| cost_of(cents));
        }
    }
    let of_most = |used: Used| std::cmp::Reverse((used.cost, used.tokens));
    models.sort_by_key(|model| of_most(model.used));
    let mut steps: Vec<StepUsageView> = steps.into_values().collect();
    steps.sort_by_key(|step| of_most(step.used));
    UsageView {
        meter: Meter::read(Metered {
            spent,
            in_progress: open,
            limit,
            ended: run.status.is_final(),
            ..Metered::default()
        }),
        granted: SpendLimit::NONE,
        billing: Some(Billing::Plan),
        models,
        steps,
    }
}

fn of_its_model(session: &SessionView) -> ModelUsageView {
    ModelUsageView {
        provider: session.provider.clone(),
        provider_name: provider_name(&provider_id(&session.provider), session.cli),
        cli: session.cli,
        model: Some(session.model.clone()),
        model_name: session.model_name.clone(),
        sessions: 0,
        tokens: TokenTotals::default(),
        used: Used::default(),
        in_progress: Used::default(),
        cost_by_kind: None,
        sources: vec![CostSource::Reported],
    }
}

/// Says of each step, and of what the run came to, what its sessions cost.
fn costs(held: &mut RecordedRun) {
    let cost = |sessions: &[SessionId]| {
        let of_it = held.run.sessions.iter();
        let of_it = of_it.filter(|session| sessions.contains(&session.id));
        in_words(
            of_it
                .map(amounts)
                .fold(Used::default(), |all, (ended, open)| {
                    all.plus(ended).plus(open)
                }),
        )
    };
    let all: Vec<SessionId> = held.run.sessions.iter().map(|it| it.id.clone()).collect();
    for entry in &mut held.thread.entries {
        if let ThreadEntryBody::Step {
            sessions, cost: it, ..
        } = &mut entry.body
        {
            *it = cost(sessions);
        }
        if let ThreadEntryBody::Outcome { cost: it, .. } = &mut entry.body {
            *it = cost(&all);
        }
    }
}

fn in_words(used: Used) -> Option<String> {
    let alone = Metered {
        spent: used,
        ..Metered::default()
    };
    Meter::read(alone).map(|meter| meter.reader)
}

/// What `meter` of something that goes on was read from.
const fn read_again(meter: &Meter) -> Metered {
    Metered {
        spent: meter.spent,
        in_progress: meter.in_progress,
        reserved: meter.reserved,
        limit: meter.limit,
        at_least: meter.at_least,
        ended: false,
    }
}

/// Reads the meter of the run again after `change`.
fn metered(run: &mut RunView, change: impl FnOnce(&mut Metered)) {
    let Some(meter) = &run.usage.meter else {
        return;
    };
    let mut metered = read_again(meter);
    change(&mut metered);
    run.usage.meter = Meter::read(metered);
}

/// Two agents at work, each with a limit of its own: one of them runs away.
fn against_their_own_limit(held: &mut RecordedRun, _: i64) {
    let at_work = held.run.sessions.iter_mut().filter(|it| it.active);
    for (session, limit) in at_work.zip([dollars(5), dollars(1)]) {
        let (spent, in_progress) = amounts(session);
        if let Some(accounting) = &mut session.accounting {
            accounting.meter = Meter::read(Metered {
                spent,
                in_progress,
                limit,
                ..Metered::default()
            });
        }
    }
}

fn raised_and_reserved(held: &mut RecordedRun, _: i64) {
    held.run.usage.granted = dollars(7);
    metered(&mut held.run, |it| {
        it.reserved = used(tokens_for(150), 150, true);
    });
}

fn one_did_not_say(held: &mut RecordedRun, _: i64) {
    held.run.usage.billing = Some(Billing::ApiKey);
    if let Some(accounting) = (held.run.sessions.first_mut()).and_then(|it| it.accounting.as_mut())
    {
        accounting.uncertain = true;
    }
    metered(&mut held.run, |it| it.at_least = true);
}

fn prices_are_not_shown(held: &mut RecordedRun, _: i64) {
    held.run = held.run.clone().without_prices();
    held.thread = held.thread.clone().without_prices();
}

/// The decision of a run at its limit, with the amounts a person can add. The run it is recorded
/// from had checks fail there, and this one stopped before it ran them.
fn asks_for_an_amount(held: &mut RecordedRun, _: i64) {
    let Some(meter) = held.run.usage.meter.clone() else {
        return;
    };
    let Some(view) = &mut held.decision else {
        return;
    };
    view.about_the_checks = false;
    view.findings.clear();
    let retry = view
        .menu
        .iter_mut()
        .find(|it| it.option.as_str() == "retry");
    if let Some((retry, grant)) = retry.zip(OptionId::parse("grant").ok()) {
        retry.option = grant;
    }
    reached_its_limit(view, &meter);
    let reached = LimitReachedView::of_run(&view.node, &at_its_limit(&meter), Some(meter.clone()));
    for decision in &mut held.run.decisions {
        if decision.open {
            decision.kind = view.kind;
            decision.about_the_checks = false;
            decision.limit_reached = Some(reached.clone());
        }
    }
    let entries = &mut held.thread.entries;
    entries.retain(|entry| !matches!(entry.body, ThreadEntryBody::Checks { .. }));
    for entry in entries {
        if let ThreadEntryBody::Decision {
            decision,
            decision_kind,
            question,
            detail,
            ..
        } = &mut entry.body
        {
            if *decision == view.id {
                *decision_kind = view.kind;
                question.clone_from(&view.question);
                detail.clear();
            }
        }
    }
    stands_in_the_lists(
        held,
        "Retry a failed webhook without sending it twice.",
        "yunta/webhook-retries",
    );
}

/// Makes the run one of a day's work: with a request of its own, and without the paths of the
/// machine it was recorded on.
fn stands_in_the_lists(held: &mut RecordedRun, request: &str, branch: &str) {
    held.run.request = Some(request.to_owned());
    held.run.branch = Some(branch.to_owned());
    held.run.target = None;
    for entry in &mut held.thread.entries {
        if let ThreadEntryBody::Request { text, .. } = &mut entry.body {
            request.clone_into(text);
        }
    }
}

/// What `meter` used of its limit of dollars, which stopped the run.
fn at_its_limit(meter: &Meter) -> LimitStop {
    let used = meter.spent.plus(meter.in_progress).cost.micros();
    let allowed = meter.limit.of(Measure::Cost).unwrap_or_default();
    LimitStop::at(CapKind::Cost, used, allowed)
}

/// Makes `view` the decision about the limit that `meter` reached.
fn reached_its_limit(view: &mut DecisionView, meter: &Meter) {
    let stop = at_its_limit(meter);
    let proposal = GrantProposal::for_cap(&stop, &view.node);
    let now = read_again(meter);
    view.kind = DecisionKind::Cap;
    let at = at_cap(&stop, Prices::Shown);
    view.question = format!("{}\n{at}.", cap_question(stop.cap, view.node.as_str()));
    let mut menu = view.menu.iter_mut();
    if let Some(grant) = menu.find(|entry| entry.option.as_str() == "grant") {
        grant.label = proposal.label(Prices::Shown);
        grant.grant = Some(GrantProposalView::of(&proposal, Some(&now), None));
    }
}

fn may_not_fit(held: &mut RecordedRun, _: i64) {
    let meter = held.run.usage.meter.clone();
    if let Some((view, meter)) = held.decision.as_mut().zip(meter) {
        view.may_not_fit = Some(PlanFitView {
            line: "$9.40 left. At the average so far, the 3 tasks that did not start may use \
                   about $11.20."
                .to_owned(),
            meter,
            expected: 11_200_000,
            tasks: 3,
        });
    }
}

fn stopped_by_its_project(held: &mut RecordedRun, now: i64) {
    let limit = of_the_project(now);
    for entry in &mut held.thread.entries {
        if let ThreadEntryBody::Fact { text, .. } = &mut entry.body {
            *text = format!("{}, so the run stopped", limit.title());
        }
    }
    held.run.status = RunStatus::Stopped;
    held.run.limit_reached = Some(LimitReachedView::of_project(&limit));
    held.run.stop_reason = Some(StopReason::ProjectLimit(limit));
    stands_in_the_lists(
        held,
        "Say in the guide how a webhook is signed.",
        "yunta/webhook-guide",
    );
}

/// The daily limit of a project that its runs used whole.
fn of_the_project(now: i64) -> ProjectLimit {
    ProjectLimit {
        period: LimitPeriod::Day,
        used: used(tokens_for(10_020), 10_020, true),
        limit: dollars(100),
        starts_again_at: Timestamp::from_millis(now + 6 * HOUR_MS),
    }
}

/// What `policy.status` answers for the sample organization: its limits, and the project closest to
/// the one of a day and to the one of a month. The day is the one [`of_the_project`] tells.
pub(super) fn policy_status() -> String {
    let project = |project: &str, spent, open, limit| {
        let meter = Meter::read(Metered {
            spent: used(tokens_for(spent), spent, true),
            in_progress: used(tokens_for(open), open, true),
            limit,
            ..Metered::default()
        });
        let project = project.to_owned();
        meter.map(|meter| ProjectUsageView { project, meter })
    };
    let policy = OrgPolicy {
        per_run: dollars(50),
        per_day: dollars(100),
        per_month: SpendLimit {
            tokens: Some(2_000_000_000),
            ..dollars(1_500)
        },
        ..OrgPolicy::default()
    };
    let status = PolicyStatusView {
        prices_hidden: false,
        active: true,
        today: project(PROJECT, 9_464, 556, policy.per_day),
        this_month: project(PROJECT, 124_400, 0, policy.per_month),
        policy,
        key_id: Some("org-preview".to_owned()),
        public_key_hex: None,
        expires_at_ms: None,
        bundle: None,
        gateway_enabled: false,
    };
    serde_json::to_string_pretty(&status).unwrap_or_default()
}

/// What `sessions` of the lists used, each as its model, its cents, and whether it is still at it.
pub(super) fn of_sessions(run: &mut RunView, cents: &[u64], limit: SpendLimit) {
    for (session, cents) in run.sessions.iter_mut().zip(cents) {
        let at_work = session.active;
        let cents = if at_work {
            Cents::Open(*cents)
        } else {
            Cents::Spent(*cents)
        };
        uses(session, cents, true);
    }
    run.usage = added_up(run, limit);
}

fn provider_id(id: &str) -> ProviderId {
    ProviderId::parse(id).unwrap_or_else(|_| ProviderId::example())
}

/// What a grant of what somebody writes does to a limit of `run`. `None` for one it has not.
pub(super) fn grant_ahead(
    run: &RunView,
    cap: CapKind,
    node: Option<NodePath>,
    text: Option<&str>,
) -> Option<GrantProposalView> {
    let measure = cap.measure()?;
    let meter = run.usage.meter.as_ref()?;
    let allowed = meter.limit.of(measure)?;
    let used = meter.spent.plus(meter.in_progress).of(measure);
    let proposal = GrantProposal::ahead(cap, used, allowed, node);
    let now = read_again(meter);
    let mut view = GrantProposalView::of(&proposal, Some(&now), None);
    view.written =
        text.filter(|text| !text.trim().is_empty())
            .map(|text| match cap.notation().parse(text) {
                Ok(amount) => {
                    let proposal = GrantProposal { amount, ..proposal };
                    WrittenAmount::grants(&proposal, Some(&now))
                }
                Err(refusal) => WrittenAmount::Refused {
                    reason: refusal.to_string(),
                },
            });
    Some(view)
}

/// What the side chats of the person used in a day of a dollar.
pub(super) fn of_a_day_of_side_chat() -> Option<Meter> {
    Meter::read(Metered {
        spent: used(tokens_for(12), 12, true),
        limit: dollars(1),
        ..Metered::default()
    })
}

/// What a run that ended after `cents` came to.
pub(super) fn of_an_ended_run(cents: u64) -> Option<Meter> {
    Meter::read(Metered {
        spent: used(tokens_for(cents), cents, true),
        ended: true,
        ..Metered::default()
    })
}

/// What the models of the sample project cost, as `provider.prices` says it at `now`: one its CLI
/// reports, others from the published list, and one nobody publishes a price for.
pub(crate) fn prices(now: Timestamp) -> ProviderPricesView {
    let rate = |[input, cache_read, cache_write, cache_write_1h, output]: [u64; 5]| {
        let cents = |cents: u64| Usd::from_micros(cents * Usd::CENT.micros());
        Rate {
            input: cents(input),
            cache_read: cents(cache_read),
            cache_write: cents(cache_write),
            cache_write_1h: cents(cache_write_1h),
            output: cents(output),
        }
    };
    let model = |cli: KnownCli, model: &str, name: &str, rate, source| {
        let provider = provider_id(cli.profile().id);
        ModelPriceView {
            provider_name: provider_name(&provider, Some(cli)),
            provider,
            cli: Some(cli),
            model: model.to_owned(),
            model_name: name.to_owned(),
            over_context: None,
            rate,
            source,
        }
    };
    let opus = rate([500, 50, 625, 1_000, 2_500]);
    let sol = |rate| {
        model(
            KnownCli::Codex,
            "gpt-6.2-sol",
            "GPT 6.2 Sol",
            Some(rate),
            CostSource::Published,
        )
    };
    ProviderPricesView {
        models: vec![
            model(
                KnownCli::Claude,
                "claude-opus-5-6",
                "Opus 5.6",
                Some(opus),
                CostSource::Reported,
            ),
            sol(rate([200, 10, 250, 250, 1_000])),
            ModelPriceView {
                over_context: Some(272_000),
                ..sol(rate([400, 20, 500, 500, 1_500]))
            },
            model(
                KnownCli::Codex,
                "internal-coder-2",
                "internal-coder-2",
                None,
                CostSource::Unpriced,
            ),
            model(
                KnownCli::Antigravity,
                "gemini-4-neon",
                "Gemini 4 Neon",
                Some(rate([300, 15, 0, 0, 1_500])),
                CostSource::Published,
            ),
        ],
        updated_at: Some(Timestamp::from_millis(now.as_millis() - 26 * HOUR_MS)),
        updates: true,
        problem: None,
        hidden: false,
    }
}

/// Makes `rate`, as the configuration takes one, the person's own price of `model`.
pub(crate) fn set_price(
    prices: &mut ProviderPricesView,
    model: &str,
    rate: &serde_json::Value,
) -> Result<(), String> {
    let amount = |key: &str| {
        let written = rate.get(key).and_then(serde_json::Value::as_str);
        written.map(|text| Usd::parse(text).map_err(|error| error.to_string()))
    };
    let input = amount("input").transpose()?.unwrap_or_default();
    let of_the_cache = |key: &str| Ok::<_, String>(amount(key).transpose()?.unwrap_or(input));
    let own = Rate {
        input,
        cache_read: of_the_cache("cache_read")?,
        cache_write: of_the_cache("cache_write")?,
        cache_write_1h: of_the_cache("cache_write_1h")?,
        output: amount("output").transpose()?.unwrap_or_default(),
    };
    for priced in prices.models.iter_mut().filter(|it| it.model == model) {
        priced.rate = Some(own);
        priced.source = CostSource::Yours;
    }
    Ok(())
}

/// What is left of the plans of the person, as their CLIs say it at `now`.
pub(crate) fn quotas(now: Timestamp) -> ProviderQuotasView {
    let window = |id: &str, name: &str, models: &[&str], used_percent, hours: i64| QuotaWindow {
        id: id.to_owned(),
        name: name.to_owned(),
        models: models.iter().map(|model| (*model).to_owned()).collect(),
        used_percent,
        resets_at: Some(Timestamp::from_millis(now.as_millis() + hours * HOUR_MS)),
    };
    let plan = |cli: KnownCli, billing, windows| {
        let provider = provider_id(cli.profile().id);
        ProviderQuotaView {
            provider_name: provider_name(&provider, Some(cli)),
            provider,
            cli: Some(cli),
            billing: Some(billing),
            windows,
            read_at: Some(now),
            note: None,
            not_installed: false,
        }
    };
    ProviderQuotasView {
        providers: vec![
            plan(
                KnownCli::Claude,
                Billing::Plan,
                vec![
                    window("five_hour", "5 hours", &[], 62, 3),
                    window("seven_day", "Week", &[], 48, 71),
                    window("seven_day_opus", "Week, Opus", &["opus"], 84, 71),
                ],
            ),
            plan(
                KnownCli::Codex,
                Billing::Plan,
                vec![
                    window("primary", "5 hours", &[], 31, 2),
                    window("secondary", "Week", &[], 57, 100),
                ],
            ),
            plan(KnownCli::Antigravity, Billing::ApiKey, Vec::new()),
        ],
    }
}
