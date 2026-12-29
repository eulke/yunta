//! The settings that share one line, each with its own amount: a limit in dollars beside the same
//! limit in tokens, or the rates of one model. One button opens all the amounts of a line.
//!
//! A line reads what holds: the amount of this layer, or in a softer ink the one it inherits. Under
//! it a limit inside the limit of the run shows how much of it that is, and a limit of the
//! organization shows the project closest to it.

use super::*;
use crate::views::usage_meter::{level_mark, measured, LimitBar, MeterSize, Part};
use yunta_domain::limit_keys::LimitKeys;
use yunta_domain::settings::ConfigQuantity;
use yunta_domain::spend::{tokens_reading, Measure, MeterLevel, Usd};

/// The width of one amount: `$1,234.50` or `600,000`, and `Tokens, inherited` over it.
const AMOUNT_WIDTH: f32 = 104.;

/// The width of the buttons of a line, so the amounts of every line stand in the same columns.
const ACTIONS_WIDTH: f32 = 112.;

/// The most amounts that fit beside the words of their line. More of them go under it.
const BESIDE: usize = 2;

/// The parts of the section of limits, in the order the page has them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum LimitPart {
    CostAndTokens,
    Concurrency,
    Execution,
    Timeouts,
    Storage,
}

impl LimitPart {
    pub(super) fn of(field: &ConfigField) -> Self {
        let key = field.path.last().map_or("", String::as_str);
        if field.row.is_some() || key == "strict_budget" {
            return Self::CostAndTokens;
        }
        if key.starts_with("parallel_") || key == "max_concurrent_runs_per_repo" {
            return Self::Concurrency;
        }
        match quantity(field) {
            Some(ConfigQuantity::Money | ConfigQuantity::Tokens) => Self::CostAndTokens,
            Some(ConfigQuantity::Duration) => Self::Timeouts,
            Some(ConfigQuantity::Bytes) => Self::Storage,
            None => Self::Execution,
        }
    }

    pub(super) const fn title(self) -> &'static str {
        match self {
            Self::CostAndTokens => "Cost and tokens",
            Self::Concurrency => "Concurrency",
            Self::Execution => "Execution",
            Self::Timeouts => "Timeouts",
            Self::Storage => "Storage",
        }
    }
}

/// `fields` as a person sees them: the ones that share a line are together.
pub(super) fn lines_of<'a>(
    fields: impl IntoIterator<Item = &'a ConfigField>,
) -> Vec<Vec<&'a ConfigField>> {
    let mut lines: Vec<Vec<&ConfigField>> = Vec::new();
    for field in fields {
        match lines.last_mut() {
            Some(line)
                if field.row.is_some() && line.first().is_some_and(|it| it.row == field.row) =>
            {
                line.push(field);
            }
            _ => lines.push(vec![field]),
        }
    }
    lines
}

/// `raw` in the one way the whole product writes an amount. A text nobody can read stays as it is.
fn as_written(quantity: ConfigQuantity, raw: &str) -> String {
    match (quantity, magnitude(quantity, raw)) {
        (ConfigQuantity::Money, Ok(micros)) => Usd::from_micros(micros).write(),
        (ConfigQuantity::Tokens, Ok(tokens)) => Measure::Tokens.write(tokens),
        (ConfigQuantity::Duration | ConfigQuantity::Bytes, _) | (_, Err(_)) => raw.to_string(),
    }
}

/// What an empty amount means.
pub(super) fn empty_means(field: &ConfigField) -> &'static str {
    let key = field.path.last().map_or("", String::as_str);
    if of_a_price(field) {
        return if key.starts_with("cache_") {
            "As input"
        } else {
            "Not set"
        };
    }
    if is_one_of(LimitKeys::DOWNSTREAM, key) {
        "Nothing"
    } else {
        "No limit"
    }
}

/// Whether `key` is one of the two of a limit.
fn is_one_of(keys: LimitKeys, key: &str) -> bool {
    keys.cost == key || keys.tokens == key
}

pub(super) fn of_a_price(field: &ConfigField) -> bool {
    field.path.first().is_some_and(|group| group == "prices")
}

/// What `field` comes to for a run, as far as this page knows it.
fn holds(field: &ConfigField, values: &Value) -> Option<String> {
    let here = || value_at(values, &field.path).map(as_text);
    field
        .effective
        .clone()
        .or_else(here)
        .or_else(|| inherited(field))
}

/// The amount of a layer above, for a field this one leaves empty.
pub(super) fn inherited(field: &ConfigField) -> Option<String> {
    let above = field
        .rules
        .as_ref()
        .and_then(|rules| rules.inherited.clone());
    above.or_else(|| field.effective.clone())
}

fn sentences(text: &str) -> Vec<&str> {
    let mut sentences: Vec<&str> = text.split_inclusive(". ").map(str::trim).collect();
    sentences.retain(|sentence| !sentence.is_empty());
    sentences
}

/// What every field of `line` says, once, and then what each one says that the others do not.
fn descriptions(line: &[&ConfigField]) -> (String, Vec<String>) {
    let all: Vec<Vec<&str>> = line
        .iter()
        .map(|field| sentences(&field.description))
        .collect();
    let first = all.first().cloned().unwrap_or_default();
    let shared = first
        .iter()
        .enumerate()
        .take_while(|(at, sentence)| all.iter().all(|each| each.get(*at) == Some(sentence)))
        .count();
    let own = all.iter().map(|each| {
        let own: Vec<&str> = each.iter().skip(shared).copied().collect();
        own.join(" ")
    });
    let own = own.collect();
    let shared: Vec<&str> = first.into_iter().take(shared).collect();
    (shared.join(" "), own)
}

/// What a layer above does to one amount. Nothing when the amount is only this layer's.
struct State {
    /// What holds instead of the amount of this layer.
    holds: Option<String>,
    impact: Option<String>,
    rest: String,
}

impl State {
    fn of(field: &ConfigField, own: &str, values: &Value) -> Option<Self> {
        let unit = quantity(field)?;
        let effective = field.effective.as_deref().map(|raw| as_written(unit, raw));
        let here = value_at(values, &field.path).map(|value| as_written(unit, &as_text(value)));
        let impact = field.rules.as_ref().and_then(|rules| rules.impact.clone());
        let rest = match &impact {
            Some(impact) => own.replace(impact.as_str(), "").trim().to_string(),
            None => own.to_string(),
        };
        let state = Self {
            holds: effective.filter(|holds| here.as_ref().is_some_and(|here| here != holds)),
            impact,
            rest,
        };
        let says = state.holds.is_some() || state.impact.is_some() || !state.rest.is_empty();
        says.then_some(state)
    }
}

/// How much of the limit of a run another limit of the same run is.
struct ShareOfRun {
    bar: LimitBar,
    says: String,
}

/// The share of a run that `line` is, in dollars, or in tokens when the run has no limit in
/// dollars. `None` for the line of the run itself, and for a limit of something else.
fn share_of_run(line: &[&ConfigField], form: &ConfigForm) -> Option<ShareOfRun> {
    let key = |field: &ConfigField| match field.path.as_slice() {
        [group, key] if group == "limits" => Some(key.clone()),
        _ => None,
    };
    Measure::ALL.into_iter().find_map(|measure| {
        let of_run = LimitKeys::RUN.of(measure);
        if line
            .iter()
            .any(|field| key(field).as_deref() == Some(of_run))
        {
            return None;
        }
        let unit = match measure {
            Measure::Cost => ConfigQuantity::Money,
            Measure::Tokens => ConfigQuantity::Tokens,
        };
        let part = line.iter().find(|field| quantity(field) == Some(unit))?;
        let is_kept = is_one_of(LimitKeys::DOWNSTREAM, &key(part)?);
        let mut fields = form.fields.iter();
        let run = fields.find(|field| key(field).as_deref() == Some(of_run))?;
        let amount = |field| {
            let amount = magnitude(unit, &holds(field, &form.values)?).ok()?;
            (amount > 0).then_some(amount)
        };
        let (limit, amount) = (amount(run)?, amount(part)?);
        let bar = LimitBar::new(limit, MeterLevel::Clear);
        let (limit, words) = (measure.write(limit), measure.write(amount));
        Some(if is_kept {
            ShareOfRun {
                bar: bar.part(Part::Reserved, amount).at_the_end(),
                says: format!("{words} kept of the run's {limit}"),
            }
        } else {
            ShareOfRun {
                bar: bar.part(Part::Spent, amount),
                says: format!("{words} of the run's {limit}"),
            }
        })
    })
}

/// The project closest to the limit that `line` is, and when it used that much.
fn closest<'a>(
    line: &[&ConfigField],
    ed: &'a ConfigScopeEditorState,
) -> Option<(&'a ProjectUsageView, &'static str)> {
    let key = line.first()?.path.last()?;
    let of_day = is_one_of(LimitKeys::POLICY_DAY, key).then_some((&ed.closest.today, "today"));
    let of_month = || {
        is_one_of(LimitKeys::POLICY_MONTH, key).then_some((&ed.closest.this_month, "this month"))
    };
    let (closest, when) = of_day.or_else(of_month)?;
    Some((closest.as_ref()?, when))
}

/// `shop used $47.50 of $100 today, $9.10 of it in progress`.
fn closest_says(ProjectUsageView { project, meter }: &ProjectUsageView, when: &str) -> String {
    let goes_on = match meter.measure {
        Measure::Cost => {
            let cost = meter.in_progress.cost;
            (!cost.is_zero()).then(|| cost.reading())
        }
        Measure::Tokens => {
            let tokens = meter.in_progress.tokens;
            (tokens > 0).then(|| tokens_reading(tokens))
        }
    };
    let goes_on = goes_on.map(|amount| format!(", {amount} of it in progress"));
    let goes_on = goes_on.unwrap_or_default();
    format!("{project} used {} {when}{goes_on}", meter.amount)
}

/// The amounts that share a name, such as the cost and the tokens of `Each run`.
#[derive(Clone, Copy)]
pub(super) struct AmountLine<'a> {
    pub(super) name: &'a str,
    pub(super) fields: &'a [&'a ConfigField],
}

impl FactoryWorkspaceView {
    pub(super) fn amount_line(
        &self,
        amounts: AmountLine,
        ed: &ConfigScopeEditorState,
        form: &ConfigForm,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let AmountLine { name, fields: line } = amounts;
        let id = line
            .first()
            .map_or_else(String::new, |field| field.path.join("."));
        let (shared, own) = descriptions(line);
        let states = line.iter().zip(own).filter_map(|(field, own)| {
            let State {
                holds,
                impact,
                rest,
            } = State::of(field, &own, &form.values)?;
            let holds = holds.map(|amount| format!("{amount} holds."));
            let says = [Some(format!("{}:", field.label)), holds];
            let says: Vec<String> = says.into_iter().flatten().collect();
            let says = hint(says.join(" "), t);
            let impact = impact.map(|impact| hint(impact, t).text_color(t.tone_warning_fg()));
            let says = row(t).child(says).children(impact);
            Some(says.children((!rest.is_empty()).then(|| hint(rest, t))))
        });
        let closest = closest(line, ed);
        let shared = match closest {
            Some(_) => format!("{shared} The bar is the project closest to it."),
            None => shared,
        };
        let words = col(t)
            .flex_initial()
            .flex_grow(1.)
            .flex_basis(t.scaled(260.))
            .gap(t.space(Space::Xxs))
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(name.to_string()),
            )
            .child(hint(shared, t))
            .children(states);
        let columns = div().flex().flex_wrap().gap(t.space(Space::Sm)).children(
            line.iter()
                .map(|field| amount(name, field, &form.values, t)),
        );
        let actions = editable.then(|| self.line_actions(amounts, &id, form, t, cx));
        let (beside, under) = if line.len() > BESIDE {
            (None, Some(columns))
        } else {
            (Some(columns), None)
        };
        let top = row(t).items_start().gap(t.space(Space::Md));
        let top = top.child(words).children(beside);
        let mut body = col(t)
            .border_t_1()
            .border_color(t.border_subtle())
            .py(t.space(Space::Md))
            .debug_selector({
                let id = id.clone();
                move || format!("settings-line-{id}")
            })
            .child(top.children(actions))
            .children(under);
        if let Some(ShareOfRun { bar, says }) = share_of_run(line, form) {
            let selector = format!("settings-share-{id}");
            let id = SharedString::from(selector.clone());
            body = body.child(
                div()
                    .id(id)
                    .debug_selector(move || selector.clone())
                    .role(gpui::Role::Image)
                    .aria_label(says.clone())
                    .tooltip({
                        let (says, theme) = (SharedString::from(says), *t);
                        move |_, cx| crate::views::components::tip(says.clone(), theme, cx)
                    })
                    .child(bar.draw(MeterSize::Line, t.surface_canvas(), t)),
            );
        }
        if let Some((used, when)) = closest {
            let name = format!("{} {when}", used.project);
            let id = format!("settings-closest-{id}");
            let bar = LimitBar::of(&used.meter);
            let bar = bar.map(|bar| bar.draw_of(&id, MeterSize::Line, t.surface_canvas(), t));
            body = body
                .child(measured(id, &name, &used.meter).children(bar))
                .child(
                    row(t)
                        .children(level_mark(used.meter.level, 13., t))
                        .child(hint(closest_says(used, when), t)),
                );
        }
        body
    }

    fn line_actions(
        &self,
        AmountLine { name, fields: line }: AmountLine,
        id: &str,
        form: &ConfigForm,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let edit = format!("settings-edit-{id}");
        let opens = Editing::Line(
            name.to_string(),
            line.iter().map(|field| (*field).clone()).collect(),
        );
        let actions = row(t).justify_end().min_w(t.scaled(ACTIONS_WIDTH)).child(
            small_btn(
                &edit,
                "Edit",
                true,
                t,
                cx.listener(move |this, _, window, cx| {
                    this.begin_edit(opens.clone(), window, cx);
                }),
            )
            .aria_label(format!("Edit {name}"))
            .debug_selector({
                let edit = edit.clone();
                move || edit.clone()
            }),
        );
        let price = line.iter().find(|field| of_a_price(field));
        let model = price
            .and_then(|field| field.path.split_last())
            .map(|(_, model)| model.to_vec());
        let (label, says, unset) = match model {
            Some(model) => (
                "Remove your price",
                format!("Remove your price of {name}"),
                vec![model],
            ),
            None => (
                "Reset",
                format!("Reset {name}"),
                line.iter().map(|field| field.path.clone()).collect(),
            ),
        };
        let unset: Vec<ConfigEdit> = unset
            .into_iter()
            .filter(|path| value_at(&form.values, path).is_some())
            .map(|path| ConfigEdit::Unset { path })
            .collect();
        if unset.is_empty() {
            return actions;
        }
        let reset = format!("settings-reset-{id}");
        actions.child(
            small_btn(
                &reset,
                label,
                true,
                t,
                cx.listener(move |this, _, _, cx| this.patch_settings(unset.clone(), cx)),
            )
            .aria_label(says)
            .border_0()
            .text_color(t.ink_muted())
            .bg(gpui::transparent_black())
            .debug_selector({
                let reset = reset.clone();
                move || reset.clone()
            }),
        )
    }
}

/// One amount of a line under its name. One that comes from another layer says so.
fn amount(
    line: &str,
    field: &ConfigField,
    values: &Value,
    t: &DesktopTheme,
) -> gpui::Stateful<gpui::Div> {
    let written = |raw: String| quantity(field).map_or(raw.clone(), |unit| as_written(unit, &raw));
    let here = value_at(values, &field.path).map(|value| written(as_text(value)));
    let above = inherited(field).map(written);
    let (label, says, ink) = match (here, above) {
        (Some(here), _) => (field.label.clone(), here, t.ink_primary()),
        (None, Some(above)) => (format!("{}, inherited", field.label), above, t.ink_body()),
        (None, None) => (
            field.label.clone(),
            empty_means(field).to_string(),
            t.ink_muted(),
        ),
    };
    let selector = format!("settings-amount-{}", field.path.join("."));
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .role(gpui::Role::Label)
        .aria_label(format!("{line}, {label}: {says}"))
        .w(t.scaled(AMOUNT_WIDTH))
        .flex()
        .flex_col()
        .gap(t.space(Space::Xxs))
        .child(hint(label, t))
        .child(div().text_color(ink).child(says))
}
