//! Screen chrome on a terminal: trail with Yunta `Standing` counts, ribbon
//! collapse in `across`, rule, edge, region title, noted, and window title.

use super::{at_ends, Terminal, APART};
use crate::components::{Count, Furrow, Noted, Region, Screen, Tally};
use crate::doc::{Block, Doc};
use crate::glyphs::{Glyphs, InAscii};
use crate::line::{tone_of, Line, Tone};
use crate::width::cell_width;
use crate::words::NOTHING_NEEDS_YOU;

impl Terminal {
    /// Where the person is, from the outermost place, and the tally at the row's end.
    pub fn trail(&self, trail: &[String], tally: &Tally) -> Line {
        let glyphs = self.look.glyphs;
        let cells = self.look.width.cells();
        let within = format!(" {} ", glyphs.within());
        let places = trail
            .iter()
            .enumerate()
            .fold(Line::new(), |line, (at, place)| match at {
                0 => line.push(Tone::Strong, place.as_str()),
                _ => line
                    .push(Tone::Muted, within.as_str())
                    .push(Tone::Plain, place.as_str()),
            });
        let beside =
            |tally: &Line| cell_width(&places.text()) + APART + cell_width(&tally.text()) <= cells;
        let counted = match tally {
            Tally::Uncounted => return places.cut(cells, glyphs),
            Tally::Counted(counts) if counts.is_empty() => {
                Line::new().push(Tone::Muted, NOTHING_NEEDS_YOU)
            }
            Tally::Counted(counts) => match counted(counts, glyphs, TallyWords::Kept) {
                whole if beside(&whole) => whole,
                _ => counted(counts, glyphs, TallyWords::GivenWay),
            },
        };
        let counted = counted.cut(cells, glyphs);
        let room = cells.saturating_sub(cell_width(&counted.text()) + APART);
        at_ends(places.cut(room, glyphs), Some(counted), cells)
    }

    /// What `about` says across a screen in at most `rows` rows, collapsing any
    /// `Ribbon` block to strokes alone before truncating rows.
    pub fn across(&self, about: &Doc, rows: usize) -> Vec<Line> {
        let blocks = about.blocks();
        let mut drawn: Vec<Vec<Line>> = blocks.iter().map(|block| self.block(block)).collect();
        let mut taken: usize = drawn.iter().map(Vec::len).sum();
        for (block, lines) in blocks.iter().zip(drawn.iter_mut()) {
            let Block::Ribbon(ribbon) = block else {
                continue;
            };
            if taken <= rows {
                break;
            }
            taken = taken - lines.len() + 1;
            *lines = vec![ribbon.strokes(&self.look)];
        }
        let mut band: Vec<Line> = drawn.into_iter().flatten().collect();
        band.truncate(rows);
        band
    }

    /// The rule under the trail: the furrow of no node.
    pub fn rule(&self) -> Line {
        Furrow(Vec::new())
            .lines(&self.look)
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// The edge between the side region and the main one.
    pub fn edge(&self) -> Line {
        self.cli().edge()
    }

    /// A region's title row with optional far-end edge label.
    pub fn title(&self, region: &Region, focused: bool) -> Line {
        let glyphs = self.look.glyphs;
        let cells = self.look.width.cells();
        let first = match focused {
            true => Tone::Strong,
            false => Tone::Muted,
        };
        let Some(edge) = &region.edge else {
            return title_parts(&region.title, cells, glyphs, first);
        };
        let edge = Line::new()
            .push(Tone::Muted, edge.as_str())
            .cut(cells, glyphs);
        let room = cells.saturating_sub(cell_width(&edge.text()) + APART);
        at_ends(
            title_parts(&region.title, room, glyphs, first),
            Some(edge),
            cells,
        )
    }

    /// The note's row, cut at the row's end with the ellipsis.
    pub fn noted(&self, noted: &Noted) -> Line {
        self.cli().noted(noted)
    }

    /// Window title while `screen` stands, in ASCII where `look.glyphs` is `Ascii`.
    pub fn window_title(&self, screen: &Screen) -> Option<String> {
        match self.look.glyphs {
            Glyphs::Ascii => screen.title.in_ascii(),
            Glyphs::Unicode => screen.title.clone(),
        }
    }
}

#[derive(Clone, Copy)]
enum TallyWords {
    Kept,
    GivenWay,
}

fn counted(counts: &[Count], glyphs: Glyphs, words: TallyWords) -> Line {
    let sep = glyphs.spaced_sep();
    counts
        .iter()
        .enumerate()
        .fold(Line::new(), |line, (at, count)| {
            let mark = count.standing.mark();
            let line = match at {
                0 => line,
                _ => line.push(Tone::Muted, sep.as_str()),
            };
            let figure = match words {
                TallyWords::Kept => count.said(),
                TallyWords::GivenWay => count.runs.to_string(),
            };
            line.push(tone_of(mark), format!("{} {figure}", glyphs.mark(mark)))
        })
}

pub(super) fn title_parts(parts: &[String], cells: usize, glyphs: Glyphs, first: Tone) -> Line {
    let sep = glyphs.spaced_sep();
    let mut width = 0;
    let kept = parts
        .iter()
        .enumerate()
        .take_while(|(at, part)| {
            let joint = if *at == 0 { 0 } else { cell_width(&sep) };
            width += joint + cell_width(part);
            width <= cells
        })
        .count();
    match parts.first() {
        None => Line::new(),
        Some(name) if kept == 0 => Line::new().push(first, name.as_str()).cut(cells, glyphs),
        Some(_) => {
            parts[..kept]
                .iter()
                .enumerate()
                .fold(Line::new(), |line, (at, part)| match at {
                    0 => line.push(first, part.as_str()),
                    _ => line
                        .push(Tone::Muted, sep.as_str())
                        .push(Tone::Muted, part.as_str()),
                })
        }
    }
}

#[cfg(test)]
mod tests;
