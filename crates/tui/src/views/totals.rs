//! Totals, drawn the same on every screen: the count, and beside it only the parts of it that are
//! an exception. The rest says nothing that the total does not.

use ratatui::text::Span;
use surco_term::GlyphSet;
use yunta_domain::breakdown::{Breakdown, BreakdownPart};
use yunta_domain::grant::grouped;
use yunta_domain::mark::Mark;
use yunta_render::mark::tone_of;

use crate::theme::TuiTheme;

/// The cells before each part of a total, so that it reads as something else than the total.
const PART_GAP: &str = "  ";

/// A total that fills up: `✓ 2/3  ✕ 1`, whose tick is muted until nothing is missing. ASCII has
/// words in the place of the signs, which say less there: `2/3 done  1 failed`.
pub(crate) fn filled(total: &Breakdown, theme: &TuiTheme) -> Vec<Span<'static>> {
    let of = |count: u32| grouped(u64::from(count));
    let fraction = format!("{}/{}", of(total.done()), of(total.total()));
    let mut spans = match theme.glyphs {
        GlyphSet::Unicode => {
            let tick = match total.done() == total.total() {
                true => theme.sign(Mark::Done),
                false => theme.muted(),
            };
            let tick = Span::styled(theme.glyph(Mark::Done), tick);
            vec![tick, Span::styled(format!(" {fraction}"), theme.body())]
        }
        GlyphSet::Ascii => vec![Span::styled(format!("{fraction} done"), theme.body())],
    };
    for part in total.exceptions() {
        spans.push(Span::raw(PART_GAP));
        let sign = theme.sign(part.mark);
        match theme.glyphs {
            GlyphSet::Unicode => {
                spans.push(Span::styled(theme.glyph(part.mark), sign));
                spans.push(Span::styled(format!(" {}", of(part.count)), theme.body()));
            }
            GlyphSet::Ascii => spans.push(Span::styled(part.said(), sign)),
        }
    }
    spans
}

/// One part of a total that stays open, with its word: `✕ 3 failed`.
pub(crate) fn part(part: &BreakdownPart, theme: &TuiTheme) -> [Span<'static>; 2] {
    let words = format!(" {}", part.said());
    [
        Span::styled(theme.glyph(part.mark), theme.sign(part.mark)),
        Span::styled(words, theme.tone(tone_of(part.mark))),
    ]
}

/// What stands beside a title that says `need you`, which already counts the questions.
pub(crate) fn beside_needs_you(total: &Breakdown) -> impl Iterator<Item = &BreakdownPart> {
    let parts = total.exceptions();
    parts.filter(|part| part.mark != Mark::NeedsYou)
}

/// The part of `total` that failed.
pub(crate) fn failed(total: &Breakdown) -> Option<&BreakdownPart> {
    let mut parts = total.exceptions();
    parts.find(|part| matches!(part.mark, Mark::FailedNeedsYou | Mark::Failed))
}
