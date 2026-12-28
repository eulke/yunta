//! The card of the header's meter: what the run used and is left of its limit, what each model
//! took, and what is left of the plans behind them.
//!
//! The header has the amount at every moment, so this opens on request with the rest of it, and
//! goes from the run to what is around it. Its keys stand in its last row, because the card is
//! where a person looks while it is open.

use ratatui::text::{Line, Span};
use surco_tokens::Tone;
use yunta_domain::id::Timestamp;
use yunta_render::run_window::{UsageCard, OPEN_USAGE, RAISE_THE_LIMIT};
use yunta_render::usage::{ModelRow, NamedAmount, BY_PROVIDER, YOUR_PLANS};

use super::super::popup::{flow, Popup, Region};
use super::super::text_box::wrapped;
use super::super::usage::{self, Cell};
use crate::theme::TuiTheme;

/// The widest the card gets: a window of a plan with its bar and when it starts again in a row.
const CARD_CELLS: usize = 76;

pub(super) fn popup(card: &UsageCard, cols: usize, now: Timestamp, theme: &TuiTheme) -> Popup {
    let width = CARD_CELLS.min(cols);
    let cells = Popup::inside(width);
    let mut head = Region::default();
    for line in usage::whole(&card.meter, cells, theme) {
        head.push(line);
    }
    let mut list = Region::default();
    let parts = card.parts.iter().map(|part| named(part, theme)).collect();
    section(&mut list, "", usage::in_columns(parts, cells, theme), theme);
    let models = card.models.iter().flat_map(|model| used_by(model, theme));
    let models = usage::in_columns(models.collect(), cells, theme);
    section(&mut list, BY_PROVIDER, models, theme);
    let plans = card.plans.iter().map(|window| {
        let name = format!("{}  {}", window.provider_name, window.name);
        usage::window_of_a_plan(
            name,
            window.percent,
            window.level,
            window.resets_at,
            now,
            theme,
        )
    });
    let plans = usage::in_columns(plans.collect(), cells, theme);
    section(&mut list, YOUR_PLANS, plans, theme);
    if let Some(pays) = card.who_pays {
        list.gap();
        list.extend(wrapped(pays, cells), theme.muted());
    }

    let mut foot = Region::default();
    foot.gap();
    let raises = card.raises_the_limit.then_some(("g", RAISE_THE_LIMIT));
    let keys = [("Enter", OPEN_USAGE)].into_iter().chain(raises);
    let keys = keys.chain([("Esc", "Close")]).map(|(key, does)| {
        let key = Span::styled(key, theme.tone(Tone::Accent));
        (
            vec![key, Span::styled(format!(" {does}"), theme.body())],
            false,
        )
    });
    foot.append(flow(keys, usage::GAP, cells));
    let least = 2 + head.lines.len() + list.lines.len() + foot.lines.len();
    Popup {
        heading: "Usage".to_string(),
        head,
        list,
        foot,
        width,
        least,
        covers: true,
    }
}

fn section(region: &mut Region, title: &str, lines: Vec<Line<'static>>, theme: &TuiTheme) {
    if lines.is_empty() {
        return;
    }
    region.gap();
    if !title.is_empty() {
        region.push(Line::styled(title.to_string(), theme.primary()));
    }
    for line in lines {
        region.push(line);
    }
}

fn named(part: &NamedAmount, theme: &TuiTheme) -> Vec<Cell> {
    vec![
        Cell::words(part.name.words(), theme.muted()),
        Cell::figure(&part.says, theme.body()),
    ]
}

/// What a model used, and under it how much of that is of a turn that goes on.
fn used_by(model: &ModelRow, theme: &TuiTheme) -> Vec<Vec<Cell>> {
    let name = format!("{}  {}", model.provider_name, model.model_name);
    let cost = model.cost.as_ref().map_or("", |cost| cost.says.as_str());
    let used = vec![
        Cell::words(name, theme.body()),
        Cell::figure(&model.tokens.says, theme.muted()),
        Cell::figure(cost, theme.tone(Tone::Strong)),
    ];
    let goes_on = model.in_progress.as_ref();
    let goes_on = goes_on.map(|says| vec![Cell::words(format!("  {says}"), theme.muted())]);
    [used].into_iter().chain(goes_on).collect()
}
