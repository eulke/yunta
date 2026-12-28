//! What was used, as every screen of the terminal paints it: the words and the bar of a meter, and
//! bars at one scale.
//!
//! `yunta_render::usage` says how much, how close to the limit and how long each part is, and
//! Surco turns a bar into cells. This module puts them in the spans that the screens lay out, so
//! all of them have one sign, one weight for each word and one rule for little room: the amount
//! stays whole and the bar is what goes. The alternative, Surco's own block for a meter, decides
//! the whole row, and here the row belongs to a list, a header or a card.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use surco_core::bars::{Bars, BarsPart, BarsRow, PartMark};
use surco_core::{Certainty, MeterCell};
use surco_term::color::{resolve_cell_style, CellStyle};
use surco_term::{meter_sign, render_meter_bar, GlyphSet, TermColor};
use surco_tokens::Tone;
use unicode_segmentation::UnicodeSegmentation;
use yunta_domain::id::Timestamp;
use yunta_domain::meter::Meter;
use yunta_domain::spend::MeterLevel;
use yunta_render::run_window::{span, Granted, PlanFit};
use yunta_render::usage::{parts, split_amount, surco_bar, surco_level, PartName, RESETS};

use super::popup::flow;
use crate::geometry::{display_width, pad_to_width, truncate_to_width};
use crate::theme::TuiTheme;

/// The narrowest bar: in fewer cells its parts are too short to tell apart.
pub(crate) const NARROWEST_BAR: usize = 10;

/// The widest bar beside words: past this it grows no clearer and takes the eye off the amount.
pub(crate) const WIDEST_BAR: usize = 40;

/// The cells between a bar and the words beside it.
pub(crate) const GAP: usize = 2;

/// The cells between two names of a legend, more than between a mark and its own name.
const LEGEND_GAP: usize = 3;

/// `spans` in cells.
pub(crate) fn cells(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

// The words.

/// `words` after the sign of `level`.
pub(crate) fn signed(
    level: MeterLevel,
    words: &str,
    ink: Style,
    theme: &TuiTheme,
) -> Vec<Span<'static>> {
    let words = Span::styled(words.to_string(), ink);
    sign(level, theme).into_iter().chain([words]).collect()
}

/// What goes before an amount near its limit or at it, so that its color never says it alone.
fn sign(level: MeterLevel, theme: &TuiTheme) -> Option<Span<'static>> {
    let sign = meter_sign(surco_level(level))?;
    Some(Span::styled(
        format!("{sign} "),
        theme.tone(surco_level(level).tone()),
    ))
}

/// The amount alone, for a list: `! $22.31`, `8.68M tokens`.
pub(crate) fn figure(meter: &Meter, theme: &TuiTheme) -> Vec<Span<'static>> {
    let (figure, against) = split_amount(&meter.amount);
    let in_tokens = against.is_some_and(|against| against.ends_with(" tokens"));
    let unit = if in_tokens { " tokens" } else { "" };
    let ink = theme.tone(Tone::Strong);
    signed(meter.level, &format!("{figure}{unit}"), ink, theme)
}

/// The amount against its limit, and with less weight what has no price: `! $22.31 of $25`,
/// `$16.75 + 2.10M tokens`.
pub(crate) fn amount(meter: &Meter, theme: &TuiTheme) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = sign(meter.level, theme).into_iter().collect();
    spans.extend(unsigned_amount(meter, theme));
    spans
}

/// [`amount`] where [`left`] beside it has the sign.
pub(crate) fn unsigned_amount(meter: &Meter, theme: &TuiTheme) -> Vec<Span<'static>> {
    let (figure, against) = split_amount(&meter.amount);
    let mut spans = vec![Span::styled(figure.to_string(), theme.tone(Tone::Strong))];
    let quiet = |words: String| Span::styled(words, theme.muted());
    spans.extend(against.map(|against| quiet(format!(" {against}"))));
    spans.extend(aside(meter, theme));
    spans
}

/// What reads beside the amount with less weight.
fn aside(meter: &Meter, theme: &TuiTheme) -> Option<Span<'static>> {
    let aside = meter.aside.as_ref()?;
    let apart = if aside.starts_with('+') {
        " ".to_string()
    } else {
        format!(" {} ", theme.sep())
    };
    Some(Span::styled(format!("{apart}{aside}"), theme.muted()))
}

/// What is left of the limit: `! $2.69 left`.
fn left(meter: &Meter, theme: &TuiTheme) -> Vec<Span<'static>> {
    let Some(left) = &meter.left else {
        return Vec::new();
    };
    let ink = match meter.level {
        MeterLevel::Clear => theme.muted(),
        MeterLevel::Near | MeterLevel::Reached => theme.tone(surco_level(meter.level).tone()),
    };
    signed(meter.level, left, ink, theme)
}

/// What the parts of the bar are, when there is more than one: `$16.75 spent, $5.56 in progress`.
pub(crate) fn made_of(meter: &Meter) -> Option<String> {
    let bar = meter.bar.as_ref()?;
    if bar.in_progress == 0 && bar.reserved == 0 {
        return None;
    }
    let named: Vec<String> = parts(meter)
        .into_iter()
        .filter(|part| !matches!(part.name, PartName::Left | PartName::Limit))
        .map(|part| format!("{} {}", part.says, part.name.words().to_lowercase()))
        .collect();
    (!named.is_empty()).then(|| named.join(", "))
}

/// When something with a clock of its own has room again, as of `now`: `in 3 h 12 m`.
pub(crate) fn starts_again(at: Timestamp, now: Timestamp) -> String {
    match u64::try_from(at.as_millis().saturating_sub(now.as_millis())) {
        Ok(left) if left > 0 => format!("in {}", span(left)),
        _ => "any moment".to_string(),
    }
}

// The bar of a meter.

/// `bar` in `width` cells, or nothing where there are fewer than [`NARROWEST_BAR`].
pub(crate) fn drawn(
    bar: &surco_core::MeterBar,
    level: MeterLevel,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Span<'static>> {
    let Some(width) = u16::try_from(width).ok().filter(|_| width >= NARROWEST_BAR) else {
        return Vec::new();
    };
    let level = surco_level(level);
    let grid = render_meter_bar(bar, level, width, theme.depth, theme.glyphs);
    let mut runs: Vec<(String, CellStyle)> = Vec::new();
    for cell in grid.row(0).unwrap_or_default() {
        match runs.last_mut().filter(|(_, style)| *style == cell.style) {
            Some((words, _)) => words.push_str(&cell.symbol),
            None => runs.push((cell.symbol.clone(), cell.style)),
        }
    }
    let spans = runs.into_iter();
    spans
        .map(|(words, style)| Span::styled(words, ink(style, theme)))
        .collect()
}

/// The bar of `meter` in `width` cells. Nothing for a meter with none, as one with no limit.
pub(crate) fn bar(meter: &Meter, width: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
    let bar = meter.bar.as_ref().map(surco_bar);
    bar.map_or_else(Vec::new, |bar| drawn(&bar, meter.level, width, theme))
}

/// The bar of the limit `granted` leaves, with a mark where the limit was.
pub(crate) fn raised(granted: &Granted, width: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
    let Some(meter) = &granted.meter else {
        return Vec::new();
    };
    let spans = bar(meter, width, theme);
    let (Some(was), Some(whole)) = (granted.was, meter.bar.map(|bar| bar.limit)) else {
        return spans;
    };
    // In plain text a bar has a bracket at each end.
    let edge = usize::from(theme.glyphs == GlyphSet::Ascii);
    let inside = width.saturating_sub(2 * edge);
    // The first cell is of what was used and the last one of what the grant adds.
    let last = inside.saturating_sub(2).max(1);
    let at = edge + cell_of(was, whole, inside).clamp(1, last);
    marked(spans, at, theme)
}

/// `amount` as a length in `width` cells that stand for `of`, with a mark where `limit` is.
pub(crate) fn length(
    amount: u64,
    limit: Option<u64>,
    of: u64,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Span<'static>> {
    let row = BarsRow::new("", "").part(BarsPart::new(amount));
    let count = u16::try_from(width).unwrap_or(u16::MAX);
    let filled = Bars::new(of).cells(&row, count).into_iter();
    let mut spans: Vec<Span<'static>> = filled
        .map(|(mark, tone)| Span::styled(character(mark, theme), theme.tone(tone)))
        .collect();
    spans.resize(width, Span::raw(" "));
    match limit {
        Some(limit) => marked(spans, cell_of(limit, of, width), theme),
        None => spans,
    }
}

/// The cell of a bar of `width` that `amount` falls in, when all of it stands for `of`.
pub(crate) fn cell_of(amount: u64, of: u64, width: usize) -> usize {
    let at = u128::from(amount) * width as u128 / u128::from(of.max(1));
    let last = width.saturating_sub(1);
    usize::try_from(at).unwrap_or(last).min(last)
}

/// `spans` with the mark of a limit in the place of the cell `at`.
fn marked(spans: Vec<Span<'static>>, at: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
    let mut cells: Vec<Span<'static>> = Vec::new();
    for span in spans {
        let graphemes = span.content.graphemes(true);
        cells.extend(graphemes.map(|cell| Span::styled(cell.to_string(), span.style)));
    }
    if let Some(cell) = cells.get_mut(at) {
        *cell = Span::styled(limit_mark(theme), theme.tone(Tone::Strong));
    }
    cells
}

/// What stands for a limit inside a bar.
pub(crate) fn limit_mark(theme: &TuiTheme) -> String {
    match theme.glyphs {
        GlyphSet::Unicode => MeterCell::Limit.unicode(),
        GlyphSet::Ascii => MeterCell::Limit.ascii(),
    }
    .to_string()
}

/// The bar of a plan that may not fit: what the run used, and what the rest of it may use.
pub(crate) fn may_not_fit(fit: &PlanFit, width: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
    let bar = fit.meter.bar.as_ref().map(surco_bar);
    let bar = bar.map(|bar| bar.part(Certainty::Expected, fit.expected));
    bar.map_or_else(Vec::new, |bar| drawn(&bar, fit.meter.level, width, theme))
}

/// The amount of `meter` with what is left at the other end of the row, and its bar under them.
/// Where the row has no room for all of it, the rest goes under the bar.
pub(crate) fn whole(meter: &Meter, width: usize, theme: &TuiTheme) -> Vec<Line<'static>> {
    let bar = Some(bar(meter, width, theme)).filter(|bar| !bar.is_empty());
    let left = left(meter, theme);
    let mut beside = unsigned_amount(meter, theme);
    let taken = cells(&beside) + cells(&left);
    if !left.is_empty() && taken + GAP <= width {
        beside.push(Span::raw(" ".repeat(width - taken)));
        beside.extend(left);
        return [beside].into_iter().chain(bar).map(Line::from).collect();
    }
    let mut first = amount(meter, theme);
    let mut under = Vec::new();
    under.extend(meter.left.clone());
    if let Some(aside) = meter.aside.clone().filter(|_| cells(&first) > width) {
        first.pop();
        under.push(aside);
    }
    let under = under.into_iter();
    let under = under.map(|words| vec![Span::styled(words, theme.muted())]);
    let rows = [first].into_iter().chain(bar).chain(under);
    rows.map(Line::from).collect()
}

/// The style of a cell of Surco in the colors of this terminal.
fn ink(style: CellStyle, theme: &TuiTheme) -> Style {
    let resolved = resolve_cell_style(style, &theme.surco_theme, theme.depth);
    let color = |color: TermColor| (color != TermColor::Default).then(|| theme.to_color(color));
    let mut ink = Style {
        fg: color(resolved.fg),
        bg: color(resolved.bg),
        ..Style::default()
    };
    for (on, modifier) in [
        (resolved.bold, Modifier::BOLD),
        (resolved.dim, Modifier::DIM),
        (resolved.reverse, Modifier::REVERSED),
    ] {
        if on {
            ink = ink.add_modifier(modifier);
        }
    }
    ink
}

// A window of a plan.

/// The cells of the bar of a plan's window: a tenth of it in each one.
const WINDOW_BAR: usize = 10;

/// What the bar of a plan's window is full at: its share is a percentage.
const WHOLE_WINDOW: u64 = 100;

/// How much of a window of a plan is used, and when it starts again: `Week, Fable`, its bar,
/// `! 84% used`, `Resets in 3 h 12 m`.
pub(crate) fn window_of_a_plan(
    name: String,
    percent: u8,
    level: MeterLevel,
    resets_at: Option<Timestamp>,
    now: Timestamp,
    theme: &TuiTheme,
) -> Vec<Cell> {
    let bar = surco_core::MeterBar::new(WHOLE_WINDOW).part(Certainty::Settled, u64::from(percent));
    let ink = theme.tone(surco_level(level).tone());
    let used = signed(level, &format!("{percent}% used"), ink, theme);
    let resets = resets_at.map(|at| format!("{RESETS} {}", starts_again(at, now)));
    vec![
        Cell::words(name, theme.body()),
        Cell::Bar(drawn(&bar, level, WINDOW_BAR, theme)),
        Cell::Figure(used),
        Cell::words(resets.unwrap_or_default(), theme.muted()),
    ]
}

// Words in columns.

/// A cell of [`in_columns`].
#[derive(Debug, Clone)]
pub(crate) enum Cell {
    Words(Vec<Span<'static>>),
    /// It lines up at its end.
    Figure(Vec<Span<'static>>),
    /// It says again what the words beside it do, so it goes first.
    Bar(Vec<Span<'static>>),
}

impl Cell {
    pub(crate) fn words(words: impl Into<String>, ink: Style) -> Self {
        Self::Words(vec![Span::styled(words.into(), ink)])
    }

    pub(crate) fn figure(figure: impl Into<String>, ink: Style) -> Self {
        Self::Figure(vec![Span::styled(figure.into(), ink)])
    }

    fn spans(&self) -> &[Span<'static>] {
        match self {
            Self::Words(spans) | Self::Figure(spans) | Self::Bar(spans) => spans,
        }
    }

    const fn is_bar(&self) -> bool {
        matches!(self, Self::Bar(_))
    }
}

/// `rows` in columns as wide as what is in them. Where they do not fit in `width` the bars go,
/// and then the end of the first column.
pub(crate) fn in_columns(
    mut rows: Vec<Vec<Cell>>,
    width: usize,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let mut columns = widths(&rows);
    if taken(&columns) > width {
        for row in &mut rows {
            row.retain(|cell| !cell.is_bar());
        }
        columns = widths(&rows);
    }
    let over = taken(&columns).saturating_sub(width);
    if let Some(first) = columns.first_mut() {
        *first = first.saturating_sub(over);
    }
    let line = |row: Vec<Cell>| {
        let mut line: Vec<Span<'static>> = Vec::new();
        for (cell, column) in row
            .into_iter()
            .zip(&columns)
            .filter(|(_, column)| **column > 0)
        {
            if !line.is_empty() {
                line.push(Span::raw(" ".repeat(GAP)));
            }
            let blank = Span::raw(" ".repeat(column.saturating_sub(cells(cell.spans()))));
            match cell {
                Cell::Figure(spans) => {
                    line.push(blank);
                    line.extend(spans);
                }
                Cell::Words(spans) | Cell::Bar(spans) => {
                    line.extend(cut(spans, *column, theme));
                    line.push(blank);
                }
            }
        }
        Line::from(line)
    };
    rows.into_iter().map(line).collect()
}

fn widths(rows: &[Vec<Cell>]) -> Vec<usize> {
    let mut columns: Vec<usize> = Vec::new();
    for row in rows {
        columns.resize(columns.len().max(row.len()), 0);
        for (column, cell) in columns.iter_mut().zip(row) {
            *column = (*column).max(cells(cell.spans()));
        }
    }
    columns
}

/// The cells of `columns` with what is between them.
fn taken(columns: &[usize]) -> usize {
    let filled = columns.iter().filter(|column| **column > 0);
    let gaps = filled.count().saturating_sub(1) * GAP;
    columns.iter().sum::<usize>() + gaps
}

/// `spans` in `width` cells at most, with a sign where they were cut.
fn cut(spans: Vec<Span<'static>>, width: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
    let mut left = width;
    let mut kept = Vec::new();
    for span in spans {
        let words = truncate_to_width(&span.content, left, theme.ellipsis());
        left = left.saturating_sub(display_width(&words));
        kept.push(Span::styled(words, span.style));
    }
    kept
}

// Bars at one scale.

/// The columns of rows that have one bar each.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BarColumns {
    label: usize,
    /// Zero where only the words fit.
    bar: usize,
}

impl BarColumns {
    /// The columns of `rows` in `width` cells. The words keep theirs and the bar gives way.
    pub(crate) fn of<'a>(rows: impl IntoIterator<Item = &'a BarsRow>, width: usize) -> Self {
        let (mut label, mut value, mut has_bars) = (0, 0, false);
        for row in rows {
            label = label.max(display_width(&row.label));
            value = value.max(display_width(&row.value));
            has_bars |= !row.parts.is_empty();
        }
        let room = width.saturating_sub(label + value + 2 * GAP);
        let bar = if has_bars && room >= NARROWEST_BAR {
            room.min(WIDEST_BAR)
        } else {
            0
        };
        Self { label, bar }
    }

    /// The label of `row`, its bar at the scale of `bars`, and its figure against the right end of
    /// `width`.
    pub(crate) fn line(
        self,
        bars: &Bars,
        row: &BarsRow,
        width: usize,
        theme: &TuiTheme,
    ) -> Line<'static> {
        let value = display_width(&row.value);
        let label = self.label.min(width.saturating_sub(value + GAP));
        let mut spans = vec![Span::styled(
            pad_to_width(&row.label, label, theme.ellipsis()),
            theme.body(),
        )];
        let count = u16::try_from(self.bar).unwrap_or(u16::MAX);
        if self.bar > 0 {
            spans.push(Span::raw(" ".repeat(GAP)));
            let filled = bars.cells(row, count);
            spans.extend(
                filled
                    .into_iter()
                    .map(|(mark, tone)| Span::styled(character(mark, theme), theme.tone(tone))),
            );
        }
        let gap = width.saturating_sub(cells(&spans) + value);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(row.value.clone(), theme.tone(Tone::Strong)));
        Line::from(spans)
    }

    pub(crate) const fn draws_bars(self) -> bool {
        self.bar > 0
    }
}

/// What the marks of `bars` stand for, in as few rows as it fits.
pub(crate) fn legend(bars: &Bars, width: usize, theme: &TuiTheme) -> Vec<Line<'static>> {
    let names = bars.legend().into_iter().map(|entry| {
        let mark = Span::styled(character(entry.mark, theme), theme.tone(entry.tone));
        let name = Span::styled(format!(" {}", entry.label), theme.muted());
        (vec![mark, name], false)
    });
    flow(names.collect::<Vec<_>>(), LEGEND_GAP, width).lines
}

fn character(mark: PartMark, theme: &TuiTheme) -> String {
    match theme.glyphs {
        GlyphSet::Unicode => mark.unicode,
        GlyphSet::Ascii => mark.ascii,
    }
    .to_string()
}
