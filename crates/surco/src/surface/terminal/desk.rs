//! Adapter delegating [`Desk`] layout to [`surco_cli::Terminal::draw_desk`].

use super::Placed;
use crate::adapt::desk_to_surco_terminal;
use crate::components::Desk;
use crate::look::Look;

/// Margins and layout limits matching `surco_cli`'s desk layout.
const MARGIN: usize = 1;
/// Width of the vertical rail separator.
const RULE: usize = 3;
/// Minimum terminal width at which the rail is shown beside the pane.
const WIDE: usize = 90;
/// Share of columns allocated to the rail in tenths.
const RAIL_TENTHS: usize = 3;
/// Minimum rail width in cells.
const RAIL_LEAST: usize = 28;
/// Maximum rail width in cells.
const RAIL_MOST: usize = 44;
/// Maximum pane width in cells.
const PANE_MOST: usize = 120;

impl Desk {
    /// The cells the pane's lines may take on a terminal as wide as `look` says.
    pub fn pane_cells(look: &Look) -> usize {
        let columns = look.width.cells();
        let inner = columns.saturating_sub(2 * MARGIN);
        let rail =
            (columns >= WIDE).then(|| (columns * RAIL_TENTHS / 10).clamp(RAIL_LEAST, RAIL_MOST));
        let beside = rail.map_or(0, |rail| rail + RULE);
        inner.saturating_sub(beside).min(PANE_MOST)
    }

    /// The desk drawn in `most` rows at `look`'s width.
    pub fn drawn(&self, look: &Look, most: usize) -> Placed {
        surco_cli::Terminal::on(*look).draw_desk(&desk_to_surco_terminal(self, look), most)
    }
}

#[cfg(test)]
pub(in crate::surface::terminal) mod tests;
