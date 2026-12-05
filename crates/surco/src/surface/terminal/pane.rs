//! Region layout in a bounded pane: delegates general regions to
//! [`surco_cli::Terminal`] while preserving Yunta's `lists_runs` layout
//! (`listed`).

use super::{Paned, Terminal};
use crate::adapt::{block_to_surco_terminal, region_to_surco};
use crate::components::Region;
use crate::doc::Block;

mod listed;

#[cfg(test)]
mod horizon {
    mod tests;
}
#[cfg(test)]
mod tests;

/// How a pane spaces what it holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Spacing {
    /// A blank row under its title and between two of its blocks.
    Aired,
    /// No blank row, as a pane stands in its fewest rows.
    Close,
}

impl Terminal {
    /// Draws `region` in a pane `rows` high.
    pub fn pane(&self, region: &Region, rows: usize) -> Paned {
        self.region_paned(region, rows, false)
    }

    /// Draws `region` in a pane `rows` high in compact mode.
    pub fn pane_short_of_rows(&self, region: &Region, rows: usize) -> Paned {
        self.region_paned(region, rows, true)
    }

    /// Draws `region` in a pane `rows` high while holding `instead` blocks from a
    /// hidden companion region.
    pub fn pane_holding(
        &self,
        region: &Region,
        instead: &[Block],
        rows: usize,
        short_of_rows: bool,
    ) -> Paned {
        if instead.is_empty() {
            return self.region_paned(region, rows, short_of_rows);
        }
        if region.lists_runs {
            let spacing = match short_of_rows {
                true => Spacing::Close,
                false => Spacing::Aired,
            };
            let listed = listed::Listed::of(&region.doc).holding(instead);
            let (lines, laid) = self.listed(&listed, rows, spacing);
            return Paned {
                lines,
                cursor: None,
                laid,
            };
        }
        let surco_instead: Vec<surco_core::Block> = instead
            .iter()
            .map(|b| block_to_surco_terminal(b, &self.look))
            .collect();
        self.cli().pane_holding(
            &region_to_surco(region, &self.look, true),
            &surco_instead,
            rows,
            short_of_rows,
        )
    }

    /// Whether `region` keeps its title row when laid out in `rows` rows.
    pub fn keeps_its_title(&self, region: &Region, rows: usize, short_of_rows: bool) -> bool {
        if region.lists_runs {
            return true;
        }
        self.cli().keeps_its_title(
            &region_to_surco(region, &self.look, false),
            rows,
            short_of_rows,
        )
    }

    /// Draws `region` without its title row.
    pub fn pane_in_place_of_its_title(
        &self,
        region: &Region,
        rows: usize,
        short_of_rows: bool,
    ) -> Paned {
        if region.lists_runs {
            return self.region_paned(region, rows, short_of_rows);
        }
        self.cli().pane_in_place_of_its_title(
            &region_to_surco(region, &self.look, false),
            rows,
            short_of_rows,
        )
    }

    fn region_paned(&self, region: &Region, rows: usize, short_of_rows: bool) -> Paned {
        if region.lists_runs {
            let spacing = match short_of_rows {
                true => Spacing::Close,
                false => Spacing::Aired,
            };
            let listed = listed::Listed::of(&region.doc);
            let titled = !region.title.is_empty();
            let parted = titled && spacing == Spacing::Aired;
            if !parted || rows == 0 {
                let (lines, laid) = self.listed(&listed, rows, spacing);
                return Paned {
                    lines,
                    cursor: None,
                    laid,
                };
            }
            let (mut lines, laid) = self.listed(&listed, rows - 1, spacing);
            lines.insert(0, crate::line::Line::new());
            return Paned {
                lines,
                cursor: None,
                laid,
            };
        }
        let surco_region = region_to_surco(region, &self.look, false);
        match short_of_rows {
            true => self.cli().pane_short_of_rows(&surco_region, rows),
            false => self.cli().pane(&surco_region, rows),
        }
    }
}
