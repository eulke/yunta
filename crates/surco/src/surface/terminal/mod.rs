//! A document on a terminal: delegates universal blocks and prompts to
//! [`surco_cli::Terminal`] while preserving Yunta domain blocks (`Furrow`,
//! `Ribbon`, `Runs`, `NodeTable`, `AtAGlance`, `Wordmark`).

pub use surco_cli::{said_whole, BoxSize, Paned, Placed};
pub use surco_core::Block as SurcoBlock;

use crate::adapt::{
    attention_to_surco, block_to_surco_terminal, form_to_surco_terminal, overlay_to_surco,
    wordmark_to_surco,
};
use crate::components::{
    Attention, Fold, Form, Horizon, Lead, Legend, Meter, Overlay, Section, WordChoice,
};
use crate::doc::{Block, Doc};
use crate::glyphs::Glyphs;
use crate::line::{tone_of, Line, Tone};
use crate::look::{Look, Width};
use crate::paint::PaintExt;
use crate::surface::Surface;
use crate::width::{cell_width, wrap_unbroken, INDENT};
use crate::words::Standing;

mod at_a_glance;
mod desk;
#[cfg(test)]
mod form_foot {
    mod structural_tests;
    mod tests;
}
mod page;
mod pane;
mod ribbon;
pub(crate) mod runs;
mod screen;
pub(crate) mod table;
mod wordmark;

#[cfg(test)]
mod attention {
    mod tests;
}
#[cfg(test)]
mod boxed {
    mod tests;
}
#[cfg(test)]
pub(in crate::surface::terminal) mod card {
    pub(in crate::surface::terminal) mod tests;
}
#[cfg(test)]
mod checklist {
    mod tests;
}
#[cfg(test)]
mod horizon {
    mod tests;
}
#[cfg(test)]
mod next {
    mod tests;
}

/// The label a checklist or concern puts before what a finding means.
pub(in crate::surface) const SO: &str = "so";
/// The label a checklist or concern puts before what makes a finding hold.
pub(in crate::surface) const FIX: &str = "fix";
/// The heading of next steps.
pub(in crate::surface) const NEXT: &str = "next";
/// The word that parts two options at a prompt.
#[allow(dead_code)]
pub(in crate::surface) const OR: &str = "or";
/// The label before a problem's help lines.
pub(in crate::surface) const HELP: &str = "help:";
/// The label before a command refusal.
pub(in crate::surface) const REFUSED: &str = "error:";

/// The cells between what stands at the two ends of a row.
const APART: usize = 2;

/// `left` at the start of `cells` cells and `right` at its far end.
fn at_ends(left: Line, right: Option<Line>, cells: usize) -> Line {
    let Some(right) = right else {
        return left;
    };
    let gap = cells.saturating_sub(cell_width(&left.text()) + cell_width(&right.text()));
    left.plain(" ".repeat(gap)).then(right)
}

/// A terminal stream, by how its lines look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terminal {
    pub look: Look,
}

impl Terminal {
    pub fn on(look: Look) -> Self {
        Terminal { look }
    }

    pub(in crate::surface) fn at_width(&self, width: Width) -> Terminal {
        Terminal {
            look: Look { width, ..self.look },
        }
    }

    pub(crate) fn cli(&self) -> surco_cli::Terminal {
        surco_cli::Terminal::on(self.look)
    }

    /// The strokes of a run's furrow in at most `room` cells.
    pub fn furrow(&self, nodes: &[Standing], room: usize) -> Line {
        let cells = page::furrow_cells(nodes.len(), room);
        page::strokes(nodes, cells, page::spaced(nodes.len(), cells), &self.look)
    }

    /// `doc` laid out for this stream in document rhythm.
    pub fn lines(&self, doc: &Doc) -> Vec<Line> {
        self.in_rhythm(doc.blocks())
    }

    /// `blocks` laid out for this stream in document rhythm.
    pub(crate) fn in_rhythm(&self, blocks: &[Block]) -> Vec<Line> {
        let mut lines: Vec<Line> = Vec::new();
        let mut headed = false;
        let lined = runs::LinedUp::among(blocks);
        for block in blocks {
            let mut drawn = self.block_lined_up(block, lined);
            if headed && drawn.first().is_some_and(|line| line.text().is_empty()) {
                drawn.remove(0);
            }
            let Some(first) = drawn.first() else {
                continue;
            };
            let hangs =
                headed || matches!(block, Block::Furrow(_) | Block::Ribbon(_) | Block::Gist(_));
            let spaced =
                first.text().is_empty() || lines.last().is_none_or(|line| line.text().is_empty());
            if !hangs && !spaced {
                lines.push(Line::new());
            }
            lines.extend(drawn);
            headed = matches!(block, Block::Heading(_));
        }
        let opens = lines
            .iter()
            .position(|line| !line.text().is_empty())
            .unwrap_or(lines.len());
        lines.drain(..opens);
        lines
    }

    /// Each of `blocks` laid out for this stream, in order.
    pub fn blocks(&self, blocks: &[Block]) -> Vec<Line> {
        blocks.iter().flat_map(|block| self.block(block)).collect()
    }

    /// One block laid out for this stream.
    pub fn block(&self, block: &Block) -> Vec<Line> {
        self.block_lined_up(block, runs::LinedUp::among(std::slice::from_ref(block)))
    }

    fn block_lined_up(&self, block: &Block, lined: runs::LinedUp) -> Vec<Line> {
        let drawn = self.laid(block, lined);
        let width = self.look.width;
        let folds = width.cuts() && !matches!(block, Block::SameAtAShell(_));
        match folds {
            true => drawn
                .into_iter()
                .flat_map(|line| line.rows_within(width.cells()))
                .collect(),
            false => drawn,
        }
    }

    /// Adapts `block` for inline [`surco_cli::Terminal::held`] at `columns` width.
    pub fn to_surco_held(&self, block: &Block, columns: usize) -> surco_core::Block {
        let adapt_look = match block {
            Block::Desk(_) => Look {
                width: Width::exact(columns),
                ..self.look
            },
            _ => self.look,
        };
        block_to_surco_terminal(block, &adapt_look)
    }

    /// `block` held inline on a terminal `columns` wide and `rows` high.
    pub fn held(&self, block: &Block, columns: usize, rows: usize) -> Placed {
        self.cli()
            .held(&self.to_surco_held(block, columns), columns, rows)
    }

    /// Renders a [`Legend`] row with optional far-right `anywhere` bindings.
    pub fn legend(&self, legend: &Legend, anywhere: &Legend) -> Line {
        self.cli().legend(legend, anywhere)
    }

    /// Renders a [`Legend`] row when text input is active on screen.
    pub fn typed_legend(&self, legend: &Legend) -> Line {
        self.cli().typed_legend(legend)
    }

    /// Renders a [`Horizon`] field across `rows` rows.
    pub fn horizon(&self, horizon: &Horizon, rows: usize) -> Vec<Line> {
        self.cli().horizon(horizon, rows)
    }

    /// Renders a [`Meter`] fitted to this terminal's width.
    pub fn meter(&self, meter: &Meter) -> Line {
        self.cli().meter(meter)
    }

    /// Renders a [`Meter`] in figures alone (bars omitted).
    pub fn meter_figures(&self, meter: &Meter) -> Line {
        self.cli().meter_figures(meter)
    }

    /// Renders an [`Attention`] banner tinted across the row.
    pub fn attention(&self, attention: &Attention) -> Line {
        self.cli().attention(&attention_to_surco(attention))
    }

    /// Renders a [`WordChoice`] selector line.
    pub fn word_choice(&self, choice: &WordChoice) -> Option<Line> {
        self.cli()
            .block(&surco_core::Block::WordChoice(choice.clone()))
            .into_iter()
            .next()
    }

    /// Renders `doc` scrolled to `sight` within `rows` rows.
    pub fn scrolled(
        &self,
        doc: &Doc,
        sight: crate::components::Sight,
        rows: usize,
    ) -> (Vec<Line>, crate::components::Laid) {
        let rendered = surco_core::Doc::new().with(surco_core::Block::Rows(self.lines(doc)));
        self.cli().scrolled(&rendered, sight, rows)
    }

    /// Renders `overlay` inside a rounded box `cells` wide and `rows` high.
    pub fn boxed(&self, overlay: &Overlay, cells: usize, rows: usize) -> Paned {
        self.cli()
            .boxed(&overlay_to_surco(overlay, &self.look, cells), cells, rows)
    }

    /// Computes the bounding [`BoxSize`] for `overlay` given at most `most` columns.
    pub fn box_size(&self, overlay: &Overlay, most: usize) -> BoxSize {
        self.cli()
            .box_size(&overlay_to_surco(overlay, &self.look, most), most)
    }

    fn laid(&self, block: &Block, lined: runs::LinedUp) -> Vec<Line> {
        let look = &self.look;
        match block {
            Block::Furrow(block) => block.lines(look),
            Block::Ribbon(block) => block.lines(look),
            Block::Table(block) => table::lines(block, look, false),
            Block::Nodes(block) => table::lines(&block.table(look.glyphs), look, false),
            Block::Runs(block) => block.lines(look, lined),
            Block::AtAGlance(block) => block.lines(look),
            Block::Form(form) => self.form_lines(form),
            Block::Wordmark(_) => self.cli().wordmark(&wordmark_to_surco()),
            Block::Heading(title) => self.heading(title),
            Block::Section(section) | Block::Fold(Fold(section)) => self.section(section),
            _ => self.cli().block(&block_to_surco_terminal(block, look)),
        }
    }

    fn form_lines(&self, form: &Form) -> Vec<Line> {
        self.cli()
            .block(&surco_core::Block::Form(form_to_surco_terminal(
                form, &self.look,
            )))
    }

    fn heading(&self, title: &str) -> Vec<Line> {
        std::iter::once(Line::new())
            .chain(
                wrap_unbroken(title, self.look.width.cells())
                    .into_iter()
                    .map(|part| Line::new().push(Tone::Muted, part)),
            )
            .collect()
    }

    fn section(&self, section: &Section) -> Vec<Line> {
        let inner = self.one_step_under();
        let mut lines = self.section_title(section);
        let mut after_section = false;
        for block in &section.blocks {
            let drawn = inner.block(block);
            let Some(first) = drawn.first() else {
                continue;
            };
            if after_section && !first.text().is_empty() {
                lines.push(Line::new());
            }
            lines.extend(drawn.into_iter().map(|line| match line.text().is_empty() {
                true => line,
                false => line.under(INDENT),
            }));
            after_section = matches!(block, Block::Section(_) | Block::Fold(_));
        }
        lines
    }

    pub(crate) fn one_step_under(&self) -> Terminal {
        let width = self.look.width;
        self.at_width(width.within(width.cells().saturating_sub(cell_width(INDENT))))
    }

    fn section_title(&self, section: &Section) -> Vec<Line> {
        let inner = self.one_step_under();
        let lead = match section.lead {
            Some(Lead::Mark(mark)) => Line::new()
                .push(tone_of(mark), self.look.glyphs.mark(mark).to_string())
                .plain(" "),
            Some(Lead::Ordinal(at)) => Line::new().push(Tone::Strong, format!("{at}  ")),
            Some(Lead::Pointer { on: true }) => Line::new()
                .push(Tone::Strong, self.look.glyphs.pointer().to_string())
                .plain(" "),
            Some(Lead::Pointer { on: false }) => Line::new().plain("  "),
            None => Line::new(),
        };
        let hang = " ".repeat(cell_width(&lead.text()));
        let room = inner.look.width.cells().saturating_sub(cell_width(&hang));
        let mut lines = vec![Line::new()];
        for (at, part) in section.title.wrap(room).into_iter().enumerate() {
            let part = match at {
                0 => lead.clone().then(part),
                _ => part.under(&hang),
            };
            lines.push(part.under(INDENT));
        }
        lines
    }
}

impl Surface for Terminal {
    type Output = String;

    fn draw(&self, doc: &Doc) -> String {
        self.lines(doc)
            .iter()
            .map(|line| format!("{}\n", self.look.paint.line(line)))
            .collect()
    }
}

/// Renders a [`Feed`](crate::components::Feed) untruncated via [`surco_cli::Terminal`].
pub(crate) fn feed_lines(feed: &crate::components::Feed, glyphs: Glyphs) -> Vec<Line> {
    Terminal::on(Look {
        glyphs,
        width: Width::of(Some(usize::MAX), None),
        ..Look::default()
    })
    .cli()
    .block(&surco_core::Block::Feed(feed.clone()))
}

/// Renders a [`Meter`] untruncated via [`surco_cli::Terminal`].
pub(crate) fn meter_line(meter: &Meter, glyphs: Glyphs) -> Line {
    Terminal::on(Look {
        glyphs,
        width: Width::of(Some(usize::MAX), None),
        ..Look::default()
    })
    .cli()
    .block(&surco_core::Block::Meter(meter.clone()))
    .into_iter()
    .next()
    .unwrap_or_default()
}

#[cfg(test)]
mod tests;
