//! What every screen says of what was used: the meter and its parts, who pays, what each model and
//! each step took, and what is left of the plans behind them.
//!
//! The daemon measures and words a [`Meter`], and sends every other amount as figures. This module
//! says which of them a screen shows, in which order and under which name. A length is an amount
//! against another one ([`Bar`]), never cells or pixels: each screen has its own room. What a bar
//! shows to the eye, its `reader` says to who hears the screen.
//!
//! What costs more has a deeper shade ([`TokenKind::tone`]), so the kinds go from the cheapest to
//! the dearest and their bars are read the same way in every row.
//!
//! The web says the same in its own language. What both say is in
//! `crates/testkit/data/usage_words.json`.

use std::collections::BTreeMap;

use surco_core::{BarsPart, BarsRow, Certainty, RichText};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::config::KnownCli;
use yunta_domain::grant::grouped;
use yunta_domain::id::{NodePath, Timestamp};
use yunta_domain::meter::{Meter, MeterBar};
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{
    tokens_reading, Billing, CostByKind, Measure, MeterLevel, SpendLimit, TokenTotals, Used,
};
use yunta_protocol::usage::{
    ModelUsageView, PlanFitView, ProviderQuotaView, ProviderQuotasView, StepUsageView, UsageView,
};
use yunta_protocol::views::{RunView, SessionView};

use crate::words::listed;

/// Over what each model used.
pub const BY_PROVIDER: &str = "By provider";
pub const BY_STEP: &str = "By step";
pub const BY_SESSION: &str = "By session";
/// Over the windows of the plans that matter for a run.
pub const YOUR_PLANS: &str = "Your plans";
/// Before when a window of a plan starts again, by the clock of the screen: `Resets at 18:00`.
pub const RESETS: &str = "Resets";
/// Beside figures that are the least they can be.
pub const UNCERTAIN: &str =
    "A provider did not say what one of its turns used, so the figures can be higher.";
/// In place of the prices of the models, before Yunta knows any.
pub const NO_PRICES: &str =
    "The models of your agent profiles show here once Yunta has listed them, and the ones your runs use.";
/// Beside prices the daemon took out.
pub const PRICES_HIDDEN: &str = "Your organization hides prices.";

// A meter.

/// The meter of `meter` under `label`, for the terminal, a page and the desktop app.
#[must_use]
pub(crate) fn surco_meter(label: impl Into<String>, meter: &Meter) -> surco_core::Meter {
    let (figure, against) = split_amount(&meter.amount);
    let mut value = RichText::toned(Tone::Strong, figure);
    if let Some(against) = against {
        value = value.push_tone(Tone::Muted, format!(" {against}"));
    }
    if let Some(aside) = &meter.aside {
        let apart = if aside.starts_with('+') { " " } else { " · " };
        value = value.push_tone(Tone::Muted, format!("{apart}{aside}"));
    }
    let mut drawn = surco_core::Meter::new(label, value)
        .description(&meter.reader)
        .level(surco_level(meter.level));
    if let Some(left) = &meter.left {
        drawn = drawn.note(left);
    }
    if let Some(bar) = &meter.bar {
        drawn = drawn.bar(surco_bar(bar));
    }
    drawn
}

#[must_use]
pub fn surco_bar(bar: &MeterBar) -> surco_core::MeterBar {
    let parts = [
        (Certainty::Settled, bar.spent),
        (Certainty::InProgress, bar.in_progress),
        (Certainty::Reserved, bar.reserved),
    ];
    let drawn = parts.into_iter().filter(|(_, amount)| *amount > 0);
    drawn.fold(
        surco_core::MeterBar::new(bar.limit),
        |bar, (certainty, amount)| bar.part(certainty, amount),
    )
}

/// The bar of a plan that may not fit: what the run used, and what the rest of the plan may use.
#[must_use]
pub(crate) fn plan_fit_bar(fit: &PlanFitView) -> Option<surco_core::MeterBar> {
    let bar = fit.meter.bar.as_ref()?;
    Some(surco_bar(bar).part(Certainty::Expected, fit.expected))
}

#[must_use]
pub const fn surco_level(level: MeterLevel) -> surco_core::MeterLevel {
    match level {
        MeterLevel::Clear => surco_core::MeterLevel::Clear,
        MeterLevel::Near => surco_core::MeterLevel::Near,
        MeterLevel::Reached => surco_core::MeterLevel::Reached,
    }
}

/// The figure of [`Meter::amount`] and what it is measured against, which reads with less weight:
/// `$22.31` and `of $25`.
#[must_use]
pub fn split_amount(amount: &str) -> (&str, Option<&str>) {
    match amount.find(" of ") {
        Some(at) => {
            let (figure, against) = amount.split_at(at);
            (figure, Some(against.trim_start()))
        }
        None => (amount, None),
    }
}

/// What the limit that the bar of `meter` is drawn against counts. For who may not see prices the
/// bar of a cost is a share, which is no amount of tokens.
pub(crate) fn drawn_against(meter: &Meter) -> Option<Measure> {
    let bar = meter.bar.as_ref()?;
    let in_tokens = meter.measure == Measure::Tokens && meter.limit.tokens == Some(bar.limit);
    Some(if in_tokens {
        Measure::Tokens
    } else {
        Measure::Cost
    })
}

/// One of the amounts a [`Meter`] is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartName {
    Spent,
    InProgress,
    Reserved,
    Left,
    Limit,
}

impl PartName {
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Spent => "Spent",
            Self::InProgress => "In progress",
            Self::Reserved => "Reserved",
            Self::Left => "Left",
            Self::Limit => "Limit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedAmount {
    pub name: PartName,
    /// `$16.75`, `$25 or 40M tokens`.
    pub says: String,
}

/// The amounts of `meter` by name, the ones that say something.
#[must_use]
pub fn parts(meter: &Meter) -> Vec<NamedAmount> {
    let measure = meter.measure;
    let used = |used: Used| (used.of(measure) > 0).then(|| used_in(measure, used));
    let reserved = meter.reserved.of(measure);
    let reserved = (reserved > 0).then(|| with_unit(measure, measure.rounded(reserved)));
    let left = meter.left.as_ref().map(|left| left_says(measure, left));
    let limit = (!meter.limit.is_none()).then(|| limit_says(&meter.limit));
    let named = [
        (PartName::Spent, used(meter.spent)),
        (PartName::InProgress, used(meter.in_progress)),
        (PartName::Reserved, reserved),
        (PartName::Left, left),
        (PartName::Limit, limit),
    ];
    named
        .into_iter()
        .filter_map(|(name, says)| says.map(|says| NamedAmount { name, says }))
        .collect()
}

/// [`Meter::left`] under the name `Left`, with the unit the other amounts have beside it: `$2.69`,
/// `23.1M tokens`, `1.2M tokens over`, `nothing`.
fn left_says(measure: Measure, left: &str) -> String {
    let left = left.strip_suffix(" left").unwrap_or(left);
    match left.strip_suffix(" over") {
        Some(over) => format!("{} over", with_unit(measure, over.to_string())),
        None if left.contains(|it: char| it.is_ascii_digit()) => {
            with_unit(measure, left.to_string())
        }
        None => left.to_string(),
    }
}

/// What was used, in dollars where it has a price: `$16.75`, `4.10M tokens`,
/// `$16.75 + 2.10M tokens`.
#[must_use]
pub fn used_says(used: &Used) -> String {
    let measure = if used.has_no_price() {
        Measure::Tokens
    } else {
        Measure::Cost
    };
    used_in(measure, *used)
}

/// What was used in `measure`, with its unit.
pub(crate) fn used_in(measure: Measure, used: Used) -> String {
    let says = with_unit(measure, measure.reading(used.of(measure)));
    if measure == Measure::Cost && used.unpriced_tokens > 0 {
        format!("{says} + {} tokens", tokens_reading(used.unpriced_tokens))
    } else {
        says
    }
}

fn with_unit(measure: Measure, amount: String) -> String {
    match measure {
        Measure::Cost => amount,
        Measure::Tokens => format!("{amount} tokens"),
    }
}

/// `$25`, `40M tokens`, `$25 or 40M tokens`, `no limit`.
#[must_use]
pub fn limit_says(limit: &SpendLimit) -> String {
    let amounts = amounts_of(limit);
    if amounts.is_empty() {
        "no limit".to_string()
    } else {
        amounts.join(" or ")
    }
}

/// A limit as the control that sets it reads: `No limit`, `$25 limit`, `$25 or 40M tokens`.
#[must_use]
pub fn limit_control(limit: &SpendLimit) -> String {
    match amounts_of(limit).as_slice() {
        [] => "No limit".to_string(),
        [one] => format!("{one} limit"),
        both => both.join(" or "),
    }
}

/// What people granted along the run: `The limit was raised by $7.`
#[must_use]
pub fn raised_says(granted: &SpendLimit) -> Option<String> {
    let amounts = amounts_of(granted);
    (!amounts.is_empty()).then(|| format!("The limit was raised by {}.", listed(&amounts)))
}

fn amounts_of(limit: &SpendLimit) -> Vec<String> {
    let amount = |measure: Measure| Some(with_unit(measure, measure.write(limit.of(measure)?)));
    Measure::ALL.into_iter().filter_map(amount).collect()
}

// Who pays.

/// Who pays what `usage` says. `None` when it has no dollars to speak of.
#[must_use]
pub fn who_pays(usage: &UsageView) -> Option<&'static str> {
    let used = usage
        .meter
        .as_ref()
        .map(|it| it.spent.plus(it.in_progress))?;
    let billed = usage.billing == Some(Billing::ApiKey);
    (billed || !used.cost.is_zero()).then(|| paid_by(usage.billing))
}

/// What dollars are when `billing` pays for them. `None` is who does not know, or several that
/// pay.
pub(crate) const fn paid_by(billing: Option<Billing>) -> &'static str {
    match billing {
        Some(Billing::ApiKey) => "Billed to your API key",
        Some(Billing::Plan) => "At API prices, not billed by your plans",
        None => "At API prices",
    }
}

/// What to know of the figures of `usage`, a sentence each.
#[must_use]
pub fn notes(usage: &UsageView) -> Vec<String> {
    let at_least = usage.meter.as_ref().is_some_and(|meter| meter.at_least);
    let says = [
        who_pays(usage).map(|says| format!("{says}.")),
        raised_says(&usage.granted),
        at_least.then(|| UNCERTAIN.to_string()),
    ];
    says.into_iter().flatten().collect()
}

// How much, as a length.

/// The kinds of token, from the cheapest to the dearest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    CacheRead,
    NewInput,
    /// Kept for some minutes or for an hour.
    CacheWrite,
    Output,
}

impl TokenKind {
    pub const ALL: [Self; 4] = [
        Self::CacheRead,
        Self::NewInput,
        Self::CacheWrite,
        Self::Output,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CacheRead => "Cache read",
            Self::NewInput => "New input",
            Self::CacheWrite => "Cache write",
            Self::Output => "Output",
        }
    }

    #[must_use]
    pub const fn tone(self) -> Tone {
        match self {
            Self::CacheRead => Tone::Muted,
            Self::NewInput => Tone::Info,
            Self::CacheWrite => Tone::Accent,
            Self::Output => Tone::Strong,
        }
    }

    #[must_use]
    pub const fn tokens(self, tokens: &TokenTotals) -> u64 {
        match self {
            Self::CacheRead => tokens.cache_read,
            Self::NewInput => tokens.uncached_input,
            Self::CacheWrite => tokens.cache_write,
            Self::Output => tokens.output,
        }
    }

    const fn cost(self, cost: &CostByKind) -> u64 {
        match self {
            Self::CacheRead => cost.cache_read.micros(),
            Self::NewInput => cost.input.micros(),
            Self::CacheWrite => cost.cache_write.micros(),
            Self::Output => cost.output.micros(),
        }
    }
}

/// An amount as a length: its parts against `of`, all in one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bar {
    /// What it comes to: `8.68M`, `$16.75`.
    pub says: String,
    pub parts: Vec<BarPart>,
    /// What a full bar stands for.
    pub of: u64,
    /// All of it as one sentence, for who hears it.
    pub reader: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarPart {
    /// `None` when it is no kind of token, and when nobody tells them apart.
    pub kind: Option<TokenKind>,
    pub amount: u64,
    /// What a person reads on it: `Cache read 7,912,807`, `Visit 1, $4.05, 2 sessions, Fable 5.2`.
    pub says: String,
}

impl Bar {
    fn of_kinds(
        says: String,
        whole: u64,
        kinds: impl Fn(TokenKind) -> Option<(u64, String)>,
        of: u64,
    ) -> Self {
        let part = |kind: TokenKind| {
            let (amount, reads) = kinds(kind).filter(|(amount, _)| *amount > 0)?;
            Some(BarPart {
                kind: Some(kind),
                amount,
                says: format!("{} {reads}", kind.name()),
            })
        };
        let mut parts: Vec<BarPart> = TokenKind::ALL.into_iter().filter_map(part).collect();
        let mut heard = vec![says.clone()];
        heard.extend(parts.iter().map(|part| within(&part.says)));
        if parts.is_empty() && whole > 0 {
            parts.push(BarPart {
                kind: None,
                amount: whole,
                says: says.clone(),
            });
        }
        Self {
            says,
            parts,
            of,
            reader: heard.join(", "),
        }
    }
}

/// `text` after a comma: only its first letter changes, because a model keeps its name.
fn within(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next();
    first
        .into_iter()
        .flat_map(char::to_lowercase)
        .chain(chars)
        .collect()
}

/// The row of `bar` under `label`, for the terminal, a page and the desktop app.
#[must_use]
pub fn surco_row(label: impl Into<String>, bar: &Bar) -> BarsRow {
    let row = BarsRow::new(label, &bar.says);
    bar.parts.iter().fold(row, |row, part| {
        let drawn = BarsPart::new(part.amount);
        row.part(match part.kind {
            Some(kind) => drawn.label(kind.name()).tone(kind.tone()),
            None => drawn,
        })
    })
}

/// What one model used, on two bars at the scale of everything the run used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRow {
    /// `Claude Code`.
    pub provider_name: String,
    pub cli: Option<KnownCli>,
    /// `Fable 5.2`.
    pub model_name: String,
    /// `15 sessions`.
    pub sessions: String,
    /// `$16.75`, `4.10M tokens`.
    pub used: String,
    /// `in progress` when all of it is, `$2.00 in progress` when a part of it is.
    pub in_progress: Option<String>,
    pub tokens: Bar,
    /// Absent when none of it has a price, and for who may not see prices.
    pub cost: Option<Bar>,
}

/// What each model used, in the daemon's order.
#[must_use]
pub fn by_model(models: &[ModelUsageView]) -> Vec<ModelRow> {
    let all = models.iter().fold(Used::default(), |all, model| {
        all.plus(Used {
            tokens: model.tokens.total(),
            ..model.used
        })
    });
    let row = |model: &ModelUsageView| {
        let tokens = model.tokens.total();
        let cost = model.used.cost;
        ModelRow {
            provider_name: model.provider_name.clone(),
            cli: model.cli,
            model_name: model.model_name.clone(),
            sessions: counted(model.sessions as usize, "session", "sessions"),
            used: used_says(&model.used),
            in_progress: in_progress_says(&model.in_progress, &model.used),
            tokens: Bar::of_kinds(
                with_unit(Measure::Tokens, tokens_reading(tokens)),
                tokens,
                |kind| {
                    let count = kind.tokens(&model.tokens);
                    Some((count, grouped(count)))
                },
                all.tokens,
            ),
            cost: (!cost.is_zero()).then(|| {
                Bar::of_kinds(
                    cost.reading(),
                    cost.micros(),
                    |kind| {
                        let cost = kind.cost(model.cost_by_kind.as_ref()?);
                        Some((cost, Measure::Cost.reading(cost)))
                    },
                    all.cost.micros(),
                )
            }),
        }
    };
    models.iter().map(row).collect()
}

fn in_progress_says(part: &Used, whole: &Used) -> Option<String> {
    if part.is_zero() {
        None
    } else if part == whole {
        Some("in progress".to_string())
    } else {
        Some(format!("{} in progress", used_says(part)))
    }
}

/// What one step used, against the step that used most.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRow {
    pub node: NodePath,
    pub in_progress: Option<String>,
    /// A part for each time the run came to it.
    pub bar: Bar,
}

/// What each step used, in the daemon's order. In dollars when any of them has a price, and then
/// one that has none says its tokens and has no length.
#[must_use]
pub fn by_step(run: &RunView) -> Vec<StepRow> {
    let steps = &run.usage.steps;
    let measure = if steps.iter().any(|step| !step.used.cost.is_zero()) {
        Measure::Cost
    } else {
        Measure::Tokens
    };
    let largest = steps.iter().map(|step| step.used.of(measure)).max();
    let row = |step: &StepUsageView| {
        let says = used_says(&step.used);
        let whole = step.used.of(measure);
        let mut parts = visits_of(run, &step.node, measure);
        // A session that did not say what it used would make the bar shorter than its figure.
        if parts.iter().map(|part| part.amount).sum::<u64>() != whole {
            parts.clear();
        }
        let mut heard = vec![format!("{} {says}", step.node)];
        if parts.len() > 1 {
            heard.extend(parts.iter().map(|part| within(&part.says)));
        }
        // A visit with no price beside others that have one is heard, and has no length.
        parts.retain(|part| part.amount > 0);
        if parts.is_empty() && whole > 0 {
            parts.push(BarPart {
                kind: None,
                amount: whole,
                says: says.clone(),
            });
        }
        StepRow {
            node: step.node.clone(),
            in_progress: in_progress_says(&step.in_progress, &step.used),
            bar: Bar {
                says,
                parts,
                of: largest.unwrap_or_default(),
                reader: heard.join(", "),
            },
        }
    };
    steps.iter().map(row).collect()
}

/// What each visit to `node` used, by its sessions.
fn visits_of(run: &RunView, node: &NodePath, measure: Measure) -> Vec<BarPart> {
    let mut visits: BTreeMap<u32, (Used, Vec<&SessionView>)> = BTreeMap::new();
    for session in run.sessions.iter().filter(|session| session.node == *node) {
        let Some(used) = used_by(session) else {
            continue;
        };
        let (whole, sessions) = visits.entry(session.visit).or_default();
        *whole = whole.plus(used);
        sessions.push(session);
    }
    let part = |(visit, (used, sessions)): (u32, (Used, Vec<&SessionView>))| {
        let mut models: Vec<String> = Vec::new();
        for session in &sessions {
            if !models.contains(&session.model_name) {
                models.push(session.model_name.clone());
            }
        }
        BarPart {
            kind: None,
            amount: used.of(measure),
            says: format!(
                "Visit {visit}, {}, {}, {}",
                used_says(&used),
                counted(sessions.len(), "session", "sessions"),
                listed(&models),
            ),
        }
    };
    visits.into_iter().map(part).collect()
}

/// What `session` used, the turn under way included.
pub(crate) fn used_by(session: &SessionView) -> Option<Used> {
    let meter = session.accounting.as_ref()?.meter.as_ref()?;
    Some(meter.spent.plus(meter.in_progress))
}

// The plans.

/// What is left of one window of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWindow {
    /// `Claude Code`.
    pub provider_name: String,
    pub cli: Option<KnownCli>,
    /// `Week, Fable`.
    pub name: String,
    pub percent: u8,
    /// `84% used`.
    pub used: String,
    pub level: MeterLevel,
    /// When it starts again, for the screen to say after [`RESETS`] by its own clock.
    pub resets_at: Option<Timestamp>,
    /// For who hears it: `Claude Code, Week, Fable, 84% used`.
    pub reader: String,
}

/// The windows that limit a model `run` uses, the ones that are nearly used first. A provider that
/// says nothing of a plan has none.
#[must_use]
pub fn plan_windows(run: &RunView, quotas: &ProviderQuotasView, now: Timestamp) -> Vec<PlanWindow> {
    let of_models = run.usage.models.iter();
    let of_models = of_models.map(|it| (it.provider.as_str(), it.cli, it.model.as_deref()));
    // A session that used nothing yet is no model of the usage.
    let of_sessions = run.sessions.iter();
    let of_sessions = of_sessions.map(|it| (it.provider.as_str(), it.cli, Some(it.model.as_str())));
    let models: Vec<_> = of_models.chain(of_sessions).collect();
    let matters = |quota: &ProviderQuotaView, window: &QuotaWindow| {
        let of_it = models
            .iter()
            .filter(|(provider, ..)| *provider == quota.provider.as_str());
        let limits = |(_, cli, model): &(_, _, Option<&str>)| match model {
            Some(model) => window.limits(*cli, model),
            // Nobody knows which model it is, so only what limits them all does.
            None => window.models.is_empty(),
        };
        window.holds_at(now) && of_it.into_iter().any(limits)
    };
    let shown = |quota: &ProviderQuotaView, window: &QuotaWindow| {
        let used = format!("{}% used", window.used_percent);
        PlanWindow {
            provider_name: quota.provider_name.clone(),
            cli: quota.cli,
            name: window.name.clone(),
            percent: window.used_percent,
            level: window.level(),
            resets_at: window.resets_at,
            reader: format!("{}, {}, {used}", quota.provider_name, window.name),
            used,
        }
    };
    let mut windows: Vec<PlanWindow> = Vec::new();
    for quota in &quotas.providers {
        let of_it = quota.windows.iter().filter(|it| matters(quota, it));
        windows.extend(of_it.map(|window| shown(quota, window)));
    }
    windows.sort_by_key(|window| window.level == MeterLevel::Clear);
    windows
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use surco_core::MeterCell;
    use yunta_domain::meter::Metered;
    use yunta_domain::spend::Usd;

    use super::*;

    fn dollars(cost: &str) -> Used {
        Used {
            cost: Usd::parse(cost).unwrap(),
            tokens: 1_000_000,
            unpriced_tokens: 0,
        }
    }

    fn of_25(spent: &str, in_progress: &str, reserved: &str) -> Meter {
        Meter::read(Metered {
            spent: dollars(spent),
            in_progress: dollars(in_progress),
            reserved: dollars(reserved),
            limit: SpendLimit::only(Measure::Cost, dollars("25").cost.micros()),
            ..Metered::default()
        })
        .unwrap()
    }

    fn cells(bar: &surco_core::MeterBar) -> String {
        /// A cell for each half dollar of a limit of 25.
        const HALF_DOLLARS: u16 = 50;
        let cells = bar.cells(HALF_DOLLARS).into_iter();
        cells.map(MeterCell::ascii).collect()
    }

    #[test]
    fn a_meter_is_drawn_with_its_words_its_level_and_the_part_each_amount_takes() {
        let meter = of_25("16.752577", "5.558388", "0");
        let drawn = surco_meter("Usage", &meter);
        assert_eq!(drawn.label, "Usage");
        assert_eq!(drawn.value.plain_text(), "$22.31 of $25");
        assert_eq!(drawn.note.as_deref(), Some("$2.69 left"));
        assert_eq!(drawn.description.as_deref(), Some(meter.reader.as_str()));
        assert_eq!(drawn.level, surco_core::MeterLevel::Near);
        assert_eq!(
            cells(&drawn.bar.unwrap()),
            format!("{}{}{}", "#".repeat(34), "=".repeat(11), ".".repeat(5))
        );
    }

    #[test]
    fn an_amount_of_nothing_takes_no_part_of_a_bar() {
        let bar = surco_bar(&of_25("5", "0", "2.5").bar.unwrap());
        let parts: Vec<_> = bar.parts.iter().map(|part| part.certainty).collect();
        assert_eq!(parts, [Certainty::Settled, Certainty::Reserved]);
    }

    #[test]
    fn what_reads_beside_a_figure_is_set_apart_from_it() {
        let half_priced = Meter::read(Metered {
            spent: Used {
                unpriced_tokens: 2_100_000,
                ..dollars("16.752577")
            },
            ..Metered::default()
        });
        let drawn = surco_meter("Usage", &half_priced.unwrap());
        assert_eq!(drawn.value.plain_text(), "$16.75 + 2.10M tokens");
        assert_eq!((drawn.note, drawn.bar), (None, None));

        let in_tokens = Meter::read(Metered {
            spent: Used {
                tokens: 8_679_906,
                ..dollars("16.752577")
            },
            limit: SpendLimit::only(Measure::Tokens, 40_000_000),
            ..Metered::default()
        });
        let drawn = surco_meter("Usage", &in_tokens.unwrap());
        assert_eq!(drawn.value.plain_text(), "8.68M of 40M tokens · $16.75");
    }

    #[test]
    fn a_plan_that_may_not_fit_goes_on_past_what_was_used() {
        let mut fit = PlanFitView {
            line: String::new(),
            meter: of_25("15.6", "0", "0"),
            expected: dollars("11.2").cost.micros(),
            steps: 4,
        };
        let bar = plan_fit_bar(&fit).unwrap();
        let last = bar.parts.last().unwrap();
        assert_eq!(last.certainty, Certainty::Expected);
        assert!(cells(&bar).contains('|'), "the limit is marked: {bar:?}");

        fit.meter = Meter::read(Metered {
            spent: dollars("15.6"),
            ..Metered::default()
        })
        .unwrap();
        assert_eq!(plan_fit_bar(&fit), None);
    }

    #[test]
    fn a_row_keeps_the_name_and_the_shade_of_each_kind_of_token() {
        let counts = [(TokenKind::CacheRead, 900), (TokenKind::Output, 100)];
        let count = |kind| {
            let found = counts.into_iter().find(|(it, _)| *it == kind);
            found.map(|(_, count)| (count, grouped(count)))
        };
        let row = surco_row(
            "Fable 5.2",
            &Bar::of_kinds("1.00K tokens".to_string(), 1_000, count, 1_000),
        );
        assert_eq!(
            (row.label.as_str(), row.value.as_str()),
            ("Fable 5.2", "1.00K tokens")
        );
        let parts: Vec<_> = row
            .parts
            .iter()
            .map(|part| (part.amount, part.tone))
            .collect();
        assert_eq!(parts, [(900, Tone::Muted), (100, Tone::Strong)]);
    }
}
