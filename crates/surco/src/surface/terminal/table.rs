//! Terminal table layout, delegating to [`surco_cli`] while keeping
//! non-figure column headers untruncated when a column holds fewer cells
//! than its title.

use std::borrow::Cow;

use crate::adapt::{table_to_surco, table_to_surco_terminal};
use crate::components::{Holds, Table};
use crate::line::{Line, Tone};
use crate::look::Look;
use crate::width::{cell_width, id_column, truncate, INDENT};

/// Width of the row mark and its trailing space when any row carries a mark.
const MARK_CELLS: usize = 2;

/// Cell gap immediately after a state column.
const STATE_GAP: usize = 1;

/// Cell gap between adjacent non-state columns.
const COLUMN_GAP: usize = 2;

/// Divisor capping an id column at one third of the available width.
const ID_SHARE: usize = 3;

/// Whether rendering `table` at `look` requires replacing the delegated
/// header because a non-figure column is narrower than its title.
pub(crate) fn needs_full_header(table: &Table, look: &Look) -> bool {
    if !has_figure(table) {
        return false;
    }
    let widths = column_widths(table, look.width.cells());
    has_clipped_title(table, &widths)
}

/// Renders `table` on a terminal at `look`, keeping cell id spans when
/// `keep_ids` is set and preserving non-figure column titles whole.
pub(crate) fn lines(table: &Table, look: &Look, keep_ids: bool) -> Vec<Line> {
    let sc_table = if keep_ids {
        table_to_surco(table)
    } else {
        table_to_surco_terminal(table)
    };
    let mut drawn = surco_cli::Terminal::on(*look).block(&surco_core::Block::Table(sc_table));
    if has_figure(table) {
        let widths = column_widths(table, look.width.cells());
        if has_clipped_title(table, &widths) {
            if let Some(first) = drawn.first_mut() {
                *first = header(table, &widths, look);
            }
        }
    }
    drawn
}

fn has_figure(table: &Table) -> bool {
    table
        .columns
        .iter()
        .any(|column| column.holds == Holds::Figure)
}

fn has_clipped_title(table: &Table, widths: &[usize]) -> bool {
    table
        .columns
        .iter()
        .zip(widths)
        .any(|(column, width)| column.holds != Holds::Figure && cell_width(column.title) > *width)
}

fn column_widths(table: &Table, width: usize) -> Vec<usize> {
    let held = |at: usize| {
        table
            .rows
            .iter()
            .filter_map(move |row| row.cells.get(at))
            .map(|cell| cell.text.as_str())
    };
    let mut widths: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .map(|(at, column)| match column.holds {
            Holds::State => id_column(held(at)).max(crate::words::Standing::WIDEST),
            Holds::Id => id_column(held(at)).min(width / ID_SHARE),
            Holds::Words => id_column(held(at)),
            Holds::Figure => id_column(held(at)).max(cell_width(column.title)),
            Holds::Rest | Holds::Prose => 0,
        })
        .collect();
    let gaps: usize = (1..table.columns.len()).map(|at| gap(table, at)).sum();
    let fixed = cell_width(INDENT)
        .saturating_add(mark_width(table))
        .saturating_add(gaps)
        .saturating_add(widths.iter().sum::<usize>());
    for (at, column) in table.columns.iter().enumerate() {
        if matches!(column.holds, Holds::Rest | Holds::Prose) {
            if let Some(slot) = widths.get_mut(at) {
                *slot = width.saturating_sub(fixed);
            }
        }
    }
    let excess = fixed.saturating_sub(width);
    shrink_excess(&mut widths, table, excess);
    widths
}

fn shrink_excess(widths: &mut [usize], table: &Table, mut excess: usize) {
    while excess > 0 {
        let widest = (0..widths.len())
            .filter(|at| {
                table
                    .columns
                    .get(*at)
                    .is_some_and(|column| column.holds == Holds::Words)
                    && widths.get(*at).is_some_and(|w| *w > 0)
            })
            .max_by_key(|at| widths[*at]);
        let Some(widest) = widest else {
            break;
        };
        if let Some(slot) = widths.get_mut(widest) {
            *slot -= 1;
        }
        excess -= 1;
    }
    while excess > 0 {
        let widest = (0..widths.len())
            .filter(|at| widths.get(*at).is_some_and(|w| *w > 0))
            .max_by_key(|at| widths[*at]);
        let Some(widest) = widest else {
            break;
        };
        if let Some(slot) = widths.get_mut(widest) {
            *slot -= 1;
        }
        excess -= 1;
    }
}

fn mark_width(table: &Table) -> usize {
    match table.rows.iter().any(|row| row.mark.is_some()) {
        true => MARK_CELLS,
        false => 0,
    }
}

fn gap(table: &Table, at: usize) -> usize {
    match table
        .columns
        .get(at.wrapping_sub(1))
        .map(|column| column.holds)
    {
        Some(Holds::State) => STATE_GAP,
        _ => COLUMN_GAP,
    }
}

fn header(table: &Table, widths: &[usize], look: &Look) -> Line {
    let glyphs = look.glyphs;
    let indent = cell_width(INDENT) + mark_width(table);
    let mut header = " ".repeat(indent);
    let mut target_col = indent;
    let mut wrote_title = false;
    for (at, (column, width)) in table.columns.iter().zip(widths).enumerate() {
        if at > 0 {
            target_col = target_col.saturating_add(gap(table, at));
        }
        if !column.title.is_empty() {
            let title: Cow<'_, str> =
                match column.holds == Holds::Figure && cell_width(column.title) > *width {
                    true => Cow::Owned(truncate(column.title, *width, glyphs)),
                    false => Cow::Borrowed(column.title),
                };
            let title_w = cell_width(&title);
            let current = cell_width(&header);
            let min_gap = usize::from(wrote_title);
            let pad = match column.holds {
                Holds::Figure => target_col
                    .saturating_add(*width)
                    .saturating_sub(current.saturating_add(title_w))
                    .max(min_gap),
                _ => target_col.saturating_sub(current).max(min_gap),
            };
            header.push_str(&" ".repeat(pad));
            header.push_str(&title);
            if !title.is_empty() {
                wrote_title = true;
            }
        }
        target_col = target_col.saturating_add(*width);
    }
    Line::new()
        .push(Tone::Muted, header.trim_end())
        .cut(look.width.cells(), glyphs)
}

#[cfg(test)]
mod tests;
