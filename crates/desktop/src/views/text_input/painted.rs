//! How a [`TextInput`] lays its text out in rows and paints it: wrapping, the selection, the
//! caret, the input method's marked text, and the scroll that keeps the caret in sight.
//!
//! One element does it all because the scroll depends on where the caret lands, and the caret on
//! where the lines wrap: with a scrolling container around a text element, the text jumps one
//! frame after the caret leaves the visible part.
//!
//! [`rows`] is the one reading of the painted lines. Up, down, Home, End, a click and the caret
//! all go through it, so they agree on where a wrapped line breaks.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    fill, point, px, relative, size, App, AvailableSpace, Bounds, ContentMask, DispatchPhase,
    Element, ElementInputHandler, Entity, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, LayoutId, Pixels, Point, ScrollEvent, SharedString, Style, TextAlign,
    TextRun, UnderlineStyle, Window, WrappedLine, WrappedLineLayout,
};
use unicode_segmentation::UnicodeSegmentation;

use super::{byte_offset_for_grapheme_col, prev_grapheme_boundary, TextInput};

/// A caret reads as a thin bar at every zoom.
const CARET_WIDTH: Pixels = px(1.5);

/// The caret is a little taller than the letters it stands between.
const CARET_TO_LETTER: f32 = 1.2;

/// How tall a [`TextInput`] is, and what its lines do at the right edge. The numbers are design
/// pixels, before zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Extent {
    /// One line that runs under the edge and follows the caret.
    Line,
    /// Wrapped lines as tall as the text between two heights, then scrolled inside.
    Text { least: f32, most: f32 },
    /// Unwrapped lines of source in the whole height of the container.
    Source,
}

/// One row of the text: a whole line, or the part of a wrapped line that fits the width.
pub(super) struct Row {
    /// From the first character to the end. A row that wraps ends where the next one starts.
    range: Range<usize>,
    /// Whether the next row continues this one's line.
    wraps: bool,
    /// The painted line the row is a part of, with the byte that line starts at.
    line: Option<(usize, Arc<WrappedLineLayout>)>,
}

/// Where up and down aim in every row they cross, the ones too short to hold it included.
#[derive(Debug, Clone, Copy)]
pub(super) enum Aim {
    Across(Pixels),
    Letter(usize),
}

impl Row {
    pub(super) const fn start(&self) -> usize {
        self.range.start
    }

    /// The last place the caret stands on in this row. The end of a row that wraps is the
    /// start of the next one, so there it is one letter back.
    pub(super) fn end(&self, text: &str) -> usize {
        if self.wraps {
            prev_grapheme_boundary(text, self.range.end).max(self.range.start)
        } else {
            self.range.end
        }
    }

    fn holds(&self, index: usize) -> bool {
        index >= self.range.start
            && (index < self.range.end || (!self.wraps && index == self.range.end))
    }

    fn x_of(&self, index: usize) -> Option<Pixels> {
        let (line_start, line) = self.line.as_ref()?;
        let x = |index: usize| {
            line.unwrapped_layout
                .x_for_index(index.saturating_sub(*line_start))
        };
        Some(x(index) - x(self.range.start))
    }

    pub(super) fn aim_of(&self, index: usize, text: &str) -> Aim {
        self.x_of(index).map_or_else(
            || {
                let before = text.get(self.range.start..index).unwrap_or("");
                Aim::Letter(before.graphemes(true).count())
            },
            Aim::Across,
        )
    }

    pub(super) fn index_at(&self, aim: Aim, text: &str) -> usize {
        let index = match (aim, self.line.as_ref()) {
            (Aim::Across(x), Some((line_start, line))) => {
                let row_x = line
                    .unwrapped_layout
                    .x_for_index(self.range.start.saturating_sub(*line_start));
                line_start
                    + line
                        .unwrapped_layout
                        .closest_index_for_x(row_x + x.max(px(0.)))
            }
            (Aim::Across(_), None) => self.range.start,
            (Aim::Letter(letters), _) => {
                let row = text.get(self.range.clone()).unwrap_or("");
                self.range.start + byte_offset_for_grapheme_col(row, letters)
            }
        };
        index.clamp(self.range.start, self.end(text))
    }
}

/// The rows of `text`: as `lines` paint it, or one row for each line while nothing painted it.
pub(super) fn rows(text: &str, lines: Option<&[Arc<WrappedLineLayout>]>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut start = 0;
    for (at, line) in text.split('\n').enumerate() {
        let end = start + line.len();
        let painted = lines.and_then(|lines| lines.get(at));
        let mut row_start = start;
        for boundary in painted.iter().flat_map(|line| line.wrap_boundaries()) {
            let Some(glyph) = painted
                .and_then(|line| line.runs().get(boundary.run_ix))
                .and_then(|run| run.glyphs.get(boundary.glyph_ix))
            else {
                continue;
            };
            let row_end = start + glyph.index;
            rows.push(Row {
                range: row_start..row_end,
                wraps: true,
                line: painted.map(|line| (start, Arc::clone(line))),
            });
            row_start = row_end;
        }
        rows.push(Row {
            range: row_start..end,
            wraps: false,
            line: painted.map(|line| (start, Arc::clone(line))),
        });
        start = end + 1;
    }
    rows
}

pub(super) fn row_of(rows: &[Row], index: usize) -> usize {
    rows.iter()
        .position(|row| row.holds(index))
        .unwrap_or_else(|| rows.len().saturating_sub(1))
}

/// The text as the last frame painted it.
pub(super) struct Painted {
    pub(super) text: SharedString,
    pub(super) lines: Vec<Arc<WrappedLineLayout>>,
    /// Where the first row starts in the window, above the visible part once scrolled.
    pub(super) origin: Point<Pixels>,
    pub(super) line_height: Pixels,
    pub(super) caret: Bounds<Pixels>,
}

/// Paints the text of a [`TextInput`] in the space its frame leaves.
pub(super) struct PaintedText {
    pub(super) input: Entity<TextInput>,
    pub(super) text: SharedString,
    /// Painted in place of an empty text.
    pub(super) placeholder: SharedString,
    pub(super) extent: Extent,
    pub(super) letter: Pixels,
    pub(super) line_height: Pixels,
    /// [`Extent::Text`]'s two heights with the zoom applied.
    pub(super) heights: (Pixels, Pixels),
    pub(super) ink: Hsla,
    pub(super) placeholder_ink: Hsla,
    pub(super) caret_ink: Option<Hsla>,
    pub(super) selection: Range<usize>,
    pub(super) selection_fill: Hsla,
    pub(super) marked: Option<Range<usize>>,
    pub(super) marked_ink: Hsla,
    pub(super) cursor: usize,
}

/// What [`PaintedText`] settles before it paints.
pub(super) struct Placed {
    lines: Vec<WrappedLine>,
    origin: Point<Pixels>,
    selection: Vec<Bounds<Pixels>>,
    caret: Bounds<Pixels>,
    hitbox: Hitbox,
}

impl PaintedText {
    fn shown(&self) -> (SharedString, Hsla) {
        let (text, ink) = if self.text.is_empty() {
            (&self.placeholder, self.placeholder_ink)
        } else {
            (&self.text, self.ink)
        };
        // A line break stands for one byte, and so does the space that takes its place: the
        // bytes of the painted text stay those of the text.
        let text = if self.extent == Extent::Line && text.contains('\n') {
            SharedString::from(text.replace('\n', " "))
        } else {
            text.clone()
        };
        (text, ink)
    }

    fn shape(&self, width: Option<Pixels>, window: &Window) -> Vec<WrappedLine> {
        let (text, ink) = self.shown();
        let run = |len: usize, underline: Option<UnderlineStyle>| TextRun {
            len,
            font: window.text_style().font(),
            color: ink,
            background_color: None,
            underline,
            strikethrough: None,
        };
        let marked = self
            .marked
            .clone()
            .filter(|marked| marked.end <= text.len() && !self.text.is_empty())
            .unwrap_or(0..0);
        let under = UnderlineStyle {
            thickness: px(1.),
            color: Some(self.marked_ink),
            wavy: false,
        };
        let runs = [
            run(marked.start, None),
            run(marked.len(), Some(under)),
            run(text.len() - marked.end, None),
        ];
        let width = width.filter(|_| matches!(self.extent, Extent::Text { .. }));
        window
            .text_system()
            .shape_text(text, self.letter, &runs, width, None)
            .map(|lines| lines.into_iter().collect())
            .unwrap_or_default()
    }

    fn height_of(&self, lines: &[WrappedLine]) -> Pixels {
        lines
            .iter()
            .map(|line| line.size(self.line_height).height)
            .sum()
    }
}

impl Element for PaintedText {
    type RequestLayoutState = ();
    type PrepaintState = Placed;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let layout = match self.extent {
            Extent::Line => {
                style.size.height = self.line_height.into();
                window.request_layout(style, [], cx)
            }
            Extent::Source => {
                style.size.height = relative(1.).into();
                window.request_layout(style, [], cx)
            }
            Extent::Text { .. } => {
                let measured = Self {
                    input: self.input.clone(),
                    text: self.text.clone(),
                    placeholder: self.placeholder.clone(),
                    selection: self.selection.clone(),
                    marked: self.marked.clone(),
                    ..*self
                };
                let (least, most) = self.heights;
                window.request_measured_layout(style, move |known, available, window, _| {
                    let width = known.width.or(match available.width {
                        AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    });
                    let lines = measured.shape(width, window);
                    let widest = lines.iter().map(|line| line.width()).max();
                    size(
                        width.or(widest).unwrap_or_default(),
                        measured.height_of(&lines).clamp(least, most),
                    )
                })
            }
        };
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Placed {
        let lines = self.shape(Some(bounds.size.width), window);
        let layouts: Vec<_> = lines.iter().map(|line| Arc::clone(line)).collect();
        let rows = if self.text.is_empty() {
            rows("", None)
        } else {
            rows(&self.text, Some(&layouts))
        };

        let caret_row = row_of(&rows, self.cursor);
        let caret_height = self.letter * CARET_TO_LETTER;
        let widest = lines
            .iter()
            .map(|line| line.width())
            .max()
            .unwrap_or_default();
        let width = match self.extent {
            // The spaces a line wraps at run past the width, and nothing scrolls to them.
            Extent::Text { .. } => bounds.size.width,
            Extent::Line | Extent::Source => bounds.size.width.max(widest + CARET_WIDTH),
        };
        let content = size(width, self.height_of(&lines));
        let across = rows
            .get(caret_row)
            .and_then(|row| row.x_of(self.cursor))
            .unwrap_or_default()
            .min(width - CARET_WIDTH);
        let down = self.line_height * caret_row;
        let caret = Bounds::new(point(across, down), size(CARET_WIDTH, self.line_height));

        let focused = self.input.read(cx).focus.is_focused(window);
        let scroll = self.input.update(cx, |input, _| {
            input.scroll_to_show(focused.then_some(caret), content, bounds.size)
        });
        let origin = bounds.origin - scroll;

        let mut selection = Vec::new();
        if !self.selection.is_empty() && !self.text.is_empty() {
            for (at, row) in rows.iter().enumerate() {
                let from = self.selection.start.max(row.range.start);
                let to = self.selection.end.min(row.range.end);
                let ends_here = self.selection.end <= row.range.end;
                if from > to || (from == to && ends_here) {
                    continue;
                }
                let x = |index| row.x_of(index).unwrap_or_default();
                // A selected line break shows as a sliver, so an empty line reads as selected.
                let breaks = if ends_here || row.wraps {
                    px(0.)
                } else {
                    self.letter / 3.
                };
                selection.push(Bounds::from_corners(
                    origin + point(x(from), self.line_height * at),
                    origin + point(x(to) + breaks, self.line_height * (at + 1)),
                ));
            }
        }

        let caret = Bounds::new(
            origin + caret.origin + point(px(0.), (self.line_height - caret_height) / 2.),
            size(CARET_WIDTH, caret_height),
        );
        let painted = Painted {
            text: self.text.clone(),
            lines: layouts,
            origin,
            line_height: self.line_height,
            caret,
        };
        self.input
            .update(cx, |input, _| input.painted = Some(painted));
        Placed {
            lines,
            origin,
            selection,
            caret,
            hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        placed: &mut Placed,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.input.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for part in placed.selection.drain(..) {
                window.paint_quad(fill(part, self.selection_fill));
            }
            let mut origin = placed.origin;
            for line in &placed.lines {
                // Only a missing font glyph fails here, and the rest of the text still paints.
                drop(line.paint(
                    origin,
                    self.line_height,
                    TextAlign::Left,
                    Some(bounds),
                    window,
                    cx,
                ));
                origin.y += line.size(self.line_height).height;
            }
            if let Some(ink) = self.caret_ink {
                window.paint_quad(fill(placed.caret, ink));
            }
        });

        let input = self.input.clone();
        let hitbox = placed.hitbox.clone();
        let line_height = self.line_height;
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                return;
            }
            let delta = event.delta.pixel_delta(line_height);
            // A text already at its end lets the wheel scroll what is around it.
            if input.update(cx, |input, cx| input.scroll_by(delta, cx)) {
                cx.stop_propagation();
            }
        });
    }
}
