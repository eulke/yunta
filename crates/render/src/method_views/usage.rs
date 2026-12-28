//! What was used and what it costs, as pages and as the pieces other pages take: the models of a
//! run or of several, a grant before anyone signs it, the prices the daemon knows, what is left of
//! each plan, and what the last runs of a workflow used.
//!
//! The daemon words each amount and Surco draws each bar. An organization that hides prices gets
//! the same pages without them: what has no source of its cost says nothing of it, and never that
//! nobody prices it.

use std::collections::BTreeSet;

use surco_core::{Bars, BarsPart, BarsRow, Block, Document, KeyValueRow, RichText, TableRow};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::event::CapKind;
use yunta_domain::id::Timestamp;
use yunta_domain::meter::Meter;
use yunta_domain::quota::QuotaWindow;
use yunta_domain::spend::{
    tokens_reading, write_tokens, Billing, CostSource, Measure, MeterLevel, Rate, Used,
};
use yunta_protocol::usage::{
    amount_alone, ModelPriceView, ModelUsageView, PastRunUsage, PastStepUsage, PlanFitView,
    ProviderPricesView, ProviderQuotaView, ProviderQuotasView, StepUsageView, WorkflowUsageView,
};
use yunta_protocol::views::{GrantProposalView, WrittenAmount};

use super::core::format_utc_timestamp_ms;
use crate::blocks::{
    cell_plain, cell_strong, cell_toned, col_left, col_right, hint, kv, kv_block, list_block, note,
    problem_callout, prose, section, table_block, titled_doc,
};
use crate::usage::{self, used_in, used_says, TokenKind, NO_PRICES, PRICES_HIDDEN};

/// The amount of `meter` with what stands beside it: `$22.31 of $25`, `$16.75 + 2.10M tokens`,
/// `4.10M tokens · no price`.
pub(crate) fn amount_of(meter: &Meter) -> RichText {
    usage::surco_meter("", meter).value
}

/// What `meter` says was used, for a cell of a table: `$22.31`, after the sign Surco puts before
/// the amount of a meter that is near its limit. A cell is too narrow for the limit and for what
/// has no price beside the cost, which the page of the run has. With prices hidden its share of
/// the limit is all there is to say: `89%`.
pub(crate) fn amount_cell(meter: &Meter) -> RichText {
    let used = meter.spent.plus(meter.in_progress);
    let hidden = prices_are_hidden(meter);
    let amount = match (meter.percent, amount_alone(used, meter.at_least)) {
        (Some(share), _) if hidden => format!("{share}%"),
        (_, None) => used_in(meter.measure, used),
        (_, Some(_)) if hidden => meter.amount.clone(),
        (_, Some(alone)) => alone.amount,
    };
    match meter.level {
        MeterLevel::Clear => RichText::plain(amount),
        MeterLevel::Near | MeterLevel::Reached => {
            RichText::toned(usage::surco_level(meter.level).tone(), "! ").push_plain(amount)
        }
    }
}

/// What several of `meters` used together, with no limit beside it: each has its own. One alone
/// is itself.
pub(crate) fn together<'a>(meters: impl IntoIterator<Item = &'a Meter>) -> Option<Meter> {
    let mut meters = meters.into_iter().peekable();
    let first = meters.next()?;
    if meters.peek().is_none() {
        return Some(first.clone());
    }
    let mut used = first.spent.plus(first.in_progress);
    let mut at_least = first.at_least;
    let mut hidden = prices_are_hidden(first);
    for meter in meters {
        used = used.plus(meter.spent).plus(meter.in_progress);
        at_least |= meter.at_least;
        hidden |= prices_are_hidden(meter);
    }
    let together = amount_alone(used, at_least)?;
    Some(if hidden {
        together.without_prices()
    } else {
        together
    })
}

/// Whether the daemon took the prices out of `meter`: its bar is a share, or it has tokens with no
/// price and does not say that nobody prices them.
pub(crate) fn prices_are_hidden(meter: &Meter) -> bool {
    let unpriced = meter.spent.plus(meter.in_progress).unpriced_tokens;
    meter.is_a_share() || (meter.aside.is_none() && unpriced > 0)
}

/// Before the amounts of a table: `Cost`, or `Used` for who may not see prices.
pub(crate) fn amounts_heading<'a>(meters: impl IntoIterator<Item = &'a Meter>) -> &'static str {
    if meters.into_iter().any(prices_are_hidden) {
        "Used"
    } else {
        "Cost"
    }
}

/// `meter` under the name of what it counts.
pub(crate) fn named_meter(meter: &Meter) -> surco_core::Meter {
    let name = match meter.measure {
        Measure::Cost => "cost",
        Measure::Tokens => "used",
    };
    usage::surco_meter(name, meter)
}

/// `Fable 5.2, Claude Code`.
fn model_label(model: &ModelUsageView) -> String {
    format!("{}, {}", model.model_name, model.provider_name)
}

/// What `used` cost: `$16.75`, `$16.75 + 2.10M tokens`, `no price`.
pub(crate) fn cost_in_words(used: Used) -> String {
    if used.has_no_price() {
        "no price".to_owned()
    } else {
        used_says(&used)
    }
}

/// One line for each of `models`: its name, its tokens, its cost, and what turns under way use of
/// it. `None` when there are none.
pub(crate) fn models_table(models: &[ModelUsageView]) -> Option<Block> {
    if models.is_empty() {
        return None;
    }
    // With prices hidden no model says where its cost comes from.
    let costs = models.iter().any(|model| !model.sources.is_empty());
    let going = models.iter().any(|model| !model.in_progress.is_zero());
    let mut columns = vec![col_left("Model"), col_right("Tokens")];
    if costs {
        columns.push(col_right("Cost"));
    }
    if going {
        columns.push(col_right("In progress"));
    }
    let rows = models.iter().map(|model| {
        let mut cells = vec![
            cell_strong(model_label(model)),
            cell_plain(tokens_reading(model.used.tokens)),
        ];
        if costs {
            cells.push(cell_plain(cost_in_words(model.used)));
        }
        if going {
            let part = model.in_progress;
            cells.push(cell_plain(match (part.is_zero(), costs) {
                (true, _) => String::new(),
                (false, true) => used_says(&part),
                (false, false) => tokens_reading(part.tokens),
            }));
        }
        TableRow::new(cells)
    });
    Some(table_block(columns, rows.collect()))
}

/// One row of a comparison: whose it is, its figure in words, and what its bar measures.
pub(crate) struct Compared {
    pub(crate) name: String,
    pub(crate) says: String,
    pub(crate) used: Used,
}

/// A bar for each of `rows`, the longest one full: by what it cost, or by its tokens when nothing
/// has a price. What has no price among others that have one draws no bar, since there is no
/// length to compare.
pub(crate) fn bars_of(rows: impl IntoIterator<Item = Compared>) -> Option<Bars> {
    let rows: Vec<_> = rows.into_iter().collect();
    let measure = measure_of(rows.iter().map(|row| row.used))?;
    let largest = rows.iter().map(|row| row.used.of(measure)).max()?;
    let bars = rows.into_iter().map(|row| {
        let drawn = BarsRow::new(row.name, row.says);
        match row.used.of(measure) {
            0 => drawn,
            amount => drawn.part(BarsPart::new(amount)),
        }
    });
    Some(bars.fold(Bars::new(largest), Bars::row))
}

/// What `used` is drawn by: dollars, or tokens when nothing of it has a price. `None` when there
/// is nothing.
pub(crate) fn measure_of(all: impl IntoIterator<Item = Used>) -> Option<Measure> {
    let total = all.into_iter().fold(Used::default(), Used::plus);
    if total.is_zero() {
        None
    } else if total.cost.is_zero() {
        Some(Measure::Tokens)
    } else {
        Some(Measure::Cost)
    }
}

/// The bar of each of `models`. A name two providers have says which one it is of.
pub(crate) fn models_bars(models: &[ModelUsageView]) -> Option<Bars> {
    let rows = models.iter().map(|model| {
        let same = models
            .iter()
            .filter(|other| other.model_name == model.model_name);
        let name = if same.count() > 1 {
            model_label(model)
        } else {
            model.model_name.clone()
        };
        Compared {
            name,
            says: used_says(&model.used),
            used: model.used,
        }
    });
    bars_of(rows)
}

/// The bar of each of `steps`.
pub(crate) fn steps_bars(steps: &[StepUsageView]) -> Option<Bars> {
    bars_of(steps.iter().map(|step| Compared {
        name: step.node.to_string(),
        says: used_says(&step.used),
        used: step.used,
    }))
}

/// Why the rest of a plan may not fit in what its run has left, and how far it would go.
pub(crate) fn plan_fit_blocks(fit: &PlanFitView) -> Vec<Block> {
    let drawn = surco_core::Meter {
        bar: usage::plan_fit_bar(fit),
        ..named_meter(&fit.meter)
    };
    vec![prose(&fit.line), Block::Meter(drawn)]
}

/// The amounts `proposal` has for a person to choose, each with where it leaves the limit.
pub(crate) fn grant_choices(proposal: &GrantProposalView) -> Option<Block> {
    let rows: Vec<KeyValueRow> = proposal
        .choices
        .iter()
        .map(|choice| kv(&choice.amount, &choice.line))
        .collect();
    (!rows.is_empty()).then(|| kv_block(rows))
}

/// Renders `run.grant_preview` (`yunta grant --preview`): what is used of the limit, what a person
/// can grant and where each amount leaves it, and what the amount they wrote would do.
#[must_use]
pub fn render_grant_preview(proposal: &GrantProposalView) -> Document {
    let hidden = proposal.amount.is_empty();
    let mut facts = vec![kv("limit", what_it_limits(proposal))];
    if proposal.now.is_some() || !hidden {
        facts.push(kv("used", used_of_the_limit(proposal)));
    }
    let mut doc = titled_doc("Raise a limit").with(kv_block(facts));
    if hidden {
        doc = doc.with(note(
            "There is no amount to propose while prices are hidden. Write yours.",
        ));
    } else if let Some(choices) = grant_choices(proposal) {
        doc = doc.with(section("You can grant", vec![choices]));
    } else {
        doc = doc.with(prose(format!("You can grant {}.", proposal.amount)));
    }
    match &proposal.written {
        Some(WrittenAmount::Grants { label, line, .. }) => {
            doc = doc.with(section(label, vec![prose(line)]));
        }
        Some(WrittenAmount::Refused { reason }) => doc = doc.with(problem_callout(reason, None)),
        None => {}
    }
    doc.with(note("Nothing is granted yet."))
}

/// What a grant raises, and for whom.
fn what_it_limits(proposal: &GrantProposalView) -> String {
    let what = match proposal.cap {
        CapKind::Cost => "cost of the run",
        CapKind::Tokens => "tokens of the run",
        CapKind::SessionCost => "cost of each session",
        CapKind::SessionTokens => "tokens of each session",
        CapKind::WallTime => "time of a session",
        CapKind::Visits => "visits of the run",
        CapKind::Memory => "memory of a session",
        CapKind::Processes => "processes of a session",
        CapKind::Disk => "size of the working tree",
    };
    match &proposal.node {
        Some(node) => format!("{what}, in {node}"),
        None => what.to_owned(),
    }
}

/// `$22.31 of $25`, `6m of 10m`.
fn used_of_the_limit(proposal: &GrantProposalView) -> String {
    let notation = proposal.cap.notation();
    match &proposal.now {
        Some(now) => now.amount.clone(),
        None => format!(
            "{} of {}",
            notation.reading(proposal.used),
            notation.whole(proposal.allowed)
        ),
    }
}

/// Renders `provider.prices` (`yunta provider prices`): what each model costs for a million
/// tokens of each kind, and who says so.
#[must_use]
pub fn render_provider_prices(prices: &ProviderPricesView) -> Document {
    let mut doc = titled_doc("Prices");
    if prices.models.iter().any(|model| model.rate.is_some()) {
        doc = doc.with(note("For a million tokens."));
    }
    if prices.models.is_empty() {
        doc = doc.with(prose(NO_PRICES));
    }
    for of_one in prices.models.chunk_by(|a, b| a.provider == b.provider) {
        let Some(provider) = of_one.first().map(|model| &model.provider_name) else {
            continue;
        };
        let sources: BTreeSet<CostSource> = of_one.iter().map(|model| model.source).collect();
        let tables = sources.into_iter().flat_map(|source| {
            let from_it = of_one.iter().filter(move |model| model.source == source);
            let says = match source {
                CostSource::Reported => format!("Reported by {provider}"),
                CostSource::Yours => "Your price".to_owned(),
                CostSource::Published => "Published price".to_owned(),
                CostSource::Unpriced => "No price".to_owned(),
            };
            [prose(says), rates_table(from_it)]
        });
        doc = doc.with(section(provider, tables.collect()));
    }
    if prices.hidden {
        doc = doc.with(note(PRICES_HIDDEN));
    }
    doc = doc.with(note(match prices.updated_at {
        Some(at) => format!("Published prices, updated {}.", moment(at)),
        None => "Published prices, as they came with this version of Yunta.".to_owned(),
    }));
    if !prices.updates {
        doc = doc.with(hint(
            "Yunta looks for no newer ones: the configuration has ",
            "prices.source: off",
            ".",
        ));
    }
    if let Some(problem) = &prices.problem {
        let title = format!("The newest prices did not arrive: {problem}");
        doc = doc.with(problem_callout(title, None));
    }
    doc
}

/// The kinds of token in the order a price list has them, the one every request pays first.
const PRICED_KINDS: [TokenKind; 4] = [
    TokenKind::NewInput,
    TokenKind::CacheRead,
    TokenKind::CacheWrite,
    TokenKind::Output,
];

/// A line for each of `models` with what each kind of token costs, or their names alone when there
/// is no rate to show.
fn rates_table<'a>(models: impl Iterator<Item = &'a ModelPriceView>) -> Block {
    let models: Vec<_> = models.collect();
    if models.iter().all(|model| model.rate.is_none()) {
        return list_block(false, models.into_iter().map(price_label).collect());
    }
    let kinds = PRICED_KINDS.map(|kind| col_right(kind.name()));
    let rows = models.iter().map(|model| {
        let rates = PRICED_KINDS.map(|kind| match &model.rate {
            Some(rate) => cell_plain(rate_in_words(rate, kind)),
            None => cell_toned(Tone::Muted, "unknown"),
        });
        let name = cell_strong(price_label(model));
        TableRow::new([name].into_iter().chain(rates).collect())
    });
    let columns = [col_left("Model")].into_iter().chain(kinds);
    table_block(columns.collect(), rows.collect())
}

/// `GPT 6.2 Sol`, `GPT 6.2 Sol, over 272K`.
fn price_label(model: &ModelPriceView) -> String {
    match model.over_context {
        Some(tokens) => format!("{}, over {}", model.model_name, write_tokens(tokens)),
        None => model.model_name.clone(),
    }
}

/// What a million tokens of `kind` cost at `rate`. A cache write has two prices when it is dearer
/// to keep it an hour, and none with a provider that does not charge for it.
fn rate_in_words(rate: &Rate, kind: TokenKind) -> String {
    let says = |price| rate.in_words(price).unwrap_or_else(|| "none".to_owned());
    match kind {
        TokenKind::CacheRead => says(rate.cache_read),
        TokenKind::NewInput => says(rate.input),
        TokenKind::Output => says(rate.output),
        TokenKind::CacheWrite if rate.cache_write == rate.cache_write_1h => says(rate.cache_write),
        TokenKind::CacheWrite => {
            format!(
                "{} or {}",
                says(rate.cache_write),
                says(rate.cache_write_1h)
            )
        }
    }
}

/// Who puts the price, in a word. `None` when nobody does.
pub(crate) const fn source_word(source: CostSource) -> Option<&'static str> {
    match source {
        CostSource::Reported => Some("reported"),
        CostSource::Yours => Some("yours"),
        CostSource::Published => Some("published"),
        CostSource::Unpriced => None,
    }
}

/// Renders `provider.quotas` (`yunta provider plans`): how much of each window of each plan is
/// used, and when it starts again.
#[must_use]
pub fn render_provider_quotas(quotas: &ProviderQuotasView) -> Document {
    let doc = titled_doc("Your plans");
    if quotas.providers.is_empty() {
        return doc.with(prose("No provider is configured yet."));
    }
    quotas
        .providers
        .iter()
        .map(|quota| section(&quota.provider_name, plan_blocks(quota)))
        .fold(doc, Document::with)
}

fn plan_blocks(quota: &ProviderQuotaView) -> Vec<Block> {
    let mut blocks = Vec::new();
    match quota.billing {
        Some(Billing::Plan) => blocks.push(prose("Signed in with a plan")),
        Some(Billing::ApiKey) => blocks.push(prose("Signed in with an API key")),
        None => {}
    }
    if quota.windows.is_empty() {
        // A key is known by the launch, so nobody asks its CLI and it has no time of reading.
        let why = match (quota.billing, quota.read_at) {
            (Some(Billing::ApiKey), _) => Some("An API key has no windows: it pays what it uses."),
            _ if quota.note.is_some() => None,
            (Some(Billing::Plan) | None, Some(_)) => Some("It does not say what is left."),
            (Some(Billing::Plan) | None, None) if quota.not_installed => {
                Some("It is not installed, so nobody can ask it what is left.")
            }
            (Some(Billing::Plan) | None, None) if quota.cli.is_none() => {
                Some("Yunta does not know how to ask it what is left.")
            }
            (Some(Billing::Plan) | None, None) => Some("Nobody has asked it yet what is left."),
        };
        blocks.extend(why.map(note));
    } else {
        let bars = quota.windows.iter().map(window_row);
        blocks.push(Block::Bars(bars.fold(Bars::new(WHOLE_WINDOW), Bars::row)));
    }
    if let Some(at) = quota.read_at {
        blocks.push(note(format!("Read {}", moment(at))));
    }
    blocks.extend(quota.note.as_ref().map(note));
    blocks
}

/// What a full bar of a window stands for: a CLI says how much of one is used as a percentage.
const WHOLE_WINDOW: u64 = 100;

fn window_row(window: &QuotaWindow) -> BarsRow {
    let level = window.level();
    let sign = if level == MeterLevel::Clear { "" } else { "! " };
    let used = BarsPart::new(u64::from(window.used_percent));
    BarsRow::new(&window.name, format!("{sign}{}", window_in_words(window)))
        .part(used.tone(usage::surco_level(level).tone()))
}

/// `84% used, starts again 2026-12-27 18:00 UTC`.
pub(crate) fn window_in_words(window: &QuotaWindow) -> String {
    let used = format!("{}% used", window.used_percent);
    match window.resets_at {
        Some(at) => format!("{used}, starts again {}", moment(at)),
        None => used,
    }
}

/// `2026-12-27 18:00 UTC`: nobody plans by the second of a window.
pub(crate) fn moment(at: Timestamp) -> String {
    let utc = format_utc_timestamp_ms(at.as_millis());
    let (day, time) = utc.split_once('T').unwrap_or((&utc, ""));
    let minute = time.rsplit_once(':').map_or(time, |(minute, _)| minute);
    format!("{day} {minute} UTC")
}

/// Renders `workflow.usage` (`yunta workflow usage`): what the last runs of a workflow and the
/// last sessions of each of its steps used, to look at before limiting the next one.
#[must_use]
pub fn render_workflow_usage(usage: &WorkflowUsageView) -> Document {
    let doc = titled_doc("What the last runs used");
    if usage.runs.is_empty() {
        return doc.with(prose("No run of this workflow is recorded yet."));
    }
    let runs = bars_of(usage.runs.iter().filter_map(past_run));
    let steps = bars_of(usage.steps.iter().filter_map(past_step));
    let mut sections = Vec::new();
    sections.extend(runs.map(|bars| section("Runs", vec![Block::Bars(bars)])));
    sections.extend(steps.map(|bars| section("Each session of a step", vec![Block::Bars(bars)])));
    if sections.is_empty() {
        return doc.with(prose("The last runs have no usage recorded."));
    }
    sections.into_iter().fold(doc, Document::with)
}

/// `None` for a run with no usage recorded. It used nothing, or its turns were cut before they
/// said what, and neither is an amount to compare the others with.
fn past_run(run: &PastRunUsage) -> Option<Compared> {
    let meter = run.meter.as_ref()?;
    let amount = amount_of(meter).plain_text();
    Some(Compared {
        name: run.run.short_id().to_owned(),
        says: if run.status.is_final() {
            amount
        } else {
            format!("{amount} so far")
        },
        used: used_by(meter),
    })
}

/// The least and the most that a session of the step used, of the ones with usage recorded.
/// `None` for a step that has none.
fn past_step(step: &PastStepUsage) -> Option<Compared> {
    let meters = step.sessions.iter().filter_map(|it| it.meter.as_ref());
    let meters: Vec<&Meter> = meters.collect();
    let measure = measure_of(meters.iter().map(|meter| used_by(meter)))?;
    let by_use = |meter: &&&Meter| used_by(meter).of(measure);
    let (least, most) = (
        meters.iter().min_by_key(by_use)?,
        meters.iter().max_by_key(by_use)?,
    );
    let [low, high] = [least, most].map(|meter| amount_of(meter).plain_text());
    let amounts = if low == high {
        high
    } else {
        format!("{low} to {high}")
    };
    let sessions = counted(meters.len(), "session", "sessions");
    Some(Compared {
        name: step.node.to_string(),
        says: format!("{amounts}, {sessions}"),
        used: used_by(most),
    })
}

fn used_by(meter: &Meter) -> Used {
    meter.spent.plus(meter.in_progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::limit_to_raise;
    use crate::stories::sample_limit_decision;

    /// The preview of a grant says the run only of a limit that all its steps share.
    ///
    /// Reached by: `crates/domain/src/event.rs`
    #[test]
    fn a_limit_is_named_as_the_runs_when_it_is_the_runs_alone() {
        let mut proposal = limit_to_raise(&sample_limit_decision()).unwrap().clone();
        for cap in CapKind::ALL {
            proposal.cap = cap;
            let what = what_it_limits(&proposal);
            assert_eq!(what.ends_with("of the run"), cap.belongs_to_run(), "{what}");
        }
    }
}
