//! Yunta product-specific Surco pieces implementing [`surco_core::Piece`] and
//! [`surco_core::LaysRegion`] directly without shadowing Surco types.

use surco_core::boxes::{BoxCodeLine, BoxSight, CodeLineRole};
use surco_core::width::{cell_width, wrap_unbroken, INDENT};
use surco_core::{
    window_rows, Align, Axis, Binding, Boxes, Cells, Doc, Element, Furrow, FurrowStep, Glyphs,
    Heading, Laid, LaysRegion, Line, Mark, Markup, Paned, Piece, Plow, Space, Tone, Within,
};
use surco_tokens::{Fill, TypeRole};

/// Minimum label column width in cells for [`AtAGlance`] fact tables.
const LABEL_WIDTH: usize = 12;
/// Minimum key column width in cells for [`AtAGlance`] action bindings.
const KEY_COLUMN: usize = 7;
/// Horizontal gap between key labels and descriptions when keys exceed `KEY_COLUMN`.
const KEY_GAP: usize = 2;
/// Minimum node-id column width in [`NodeRows`] tables.
const MIN_NODE_ID_WIDTH: usize = 8;
/// Minimum horizontal padding between node id and status in [`NodeRows`].
const NODE_COL_GAP: usize = 2;
/// Default rank for a completed furrow step in compact run lists.
const DEFAULT_FURROW_RANK: u8 = 5;
/// Minimum width in cells of the side index rail in [`PlanDesk`] (`0.3 * width`, clamped `28..=44`).
const DESK_RAIL_MIN_WIDTH: usize = 28;
/// Maximum width in cells of the side index rail in [`PlanDesk`].
const DESK_RAIL_MAX_WIDTH: usize = 44;
/// Numerator of the 3/10 side index rail width ratio in [`PlanDesk`].
const DESK_RAIL_RATIO_NUM: usize = 3;
/// Denominator of the 3/10 side index rail width ratio in [`PlanDesk`].
const DESK_RAIL_RATIO_DEN: usize = 10;
/// Width in cells of the vertical rail divider (` │ ` / ` | `) between rail and card.
const DESK_DIVIDER_WIDTH: usize = 3;
/// Minimum width in cells reserved for the card beside the rail in [`PlanDesk`].
const DESK_CARD_MIN_WIDTH: usize = 12;
/// Compact cell width for inline run progress furrows inside [`Runs`] rows.
const INLINE_FURROW_WIDTH: usize = 8;

/// A run seen at a glance beside a list of runs.
#[derive(Debug, Clone, PartialEq)]
pub struct AtAGlance {
    pub facts: Vec<(&'static str, String)>,
    pub acts: Option<(String, Vec<Binding>)>,
}

impl AtAGlance {
    fn said(&self) -> impl Iterator<Item = &(&'static str, String)> {
        self.facts.iter().filter(|(_, v)| !v.trim().is_empty())
    }
}

impl Piece for AtAGlance {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let width = to.width.cells();
        let widest_label = self
            .said()
            .map(|(l, _)| cell_width(l))
            .max()
            .unwrap_or(0)
            .max(LABEL_WIDTH);
        let under = " ".repeat(cell_width(INDENT) + widest_label + 1);
        let room = width.saturating_sub(cell_width(&under));
        let mut facts = Vec::new();
        for (label, value) in self.said() {
            for (at, part) in wrap_unbroken(value, room).into_iter().enumerate() {
                let lead = if at == 0 {
                    let pad = " ".repeat(widest_label.saturating_sub(cell_width(label)));
                    Line::new()
                        .plain(INDENT)
                        .push(Tone::Muted, format!("{label}{pad}"))
                        .plain(" ")
                } else {
                    Line::new().plain(under.as_str())
                };
                facts.push(to.cut(&lead.plain(part)));
            }
        }
        let mut acts = Vec::new();
        if let Some((heading, list)) = self.acts.as_ref().filter(|(_, a)| !a.is_empty()) {
            let spelled: Vec<String> = list.iter().map(|b| b.keys.label(to.glyphs)).collect();
            let widest_key = spelled.iter().map(|k| cell_width(k)).max().unwrap_or(0);
            let col = if widest_key < KEY_COLUMN {
                KEY_COLUMN
            } else {
                widest_key + KEY_GAP
            };
            acts.push(to.cut(&Line::new().push(Tone::Muted, heading.as_str())));
            for (key, act) in spelled.iter().zip(list) {
                let does = Line::new()
                    .plain(act.does.as_str())
                    .cut(width.saturating_sub(col), to.glyphs);
                let pad = " ".repeat(col.saturating_sub(cell_width(key)));
                acts.push(
                    Line::new()
                        .push(Tone::Strong, format!("{key}{pad}"))
                        .then(does),
                );
            }
        }
        let apart = (!facts.is_empty() && !acts.is_empty()).then(Line::new);
        facts.into_iter().chain(apart).chain(acts).collect()
    }

    fn markup(&self, _to: &Markup) -> String {
        let mut out = Vec::new();
        for (label, value) in self.said() {
            out.push(format!("- **{label}**: {value}"));
        }
        if let Some((heading, list)) = self.acts.as_ref().filter(|(_, a)| !a.is_empty()) {
            if !out.is_empty() {
                out.push(String::new());
            }
            out.push(format!("*{heading}*"));
            for act in list {
                out.push(format!(
                    "- `{}`: {}",
                    act.keys.label(Glyphs::Ascii),
                    act.does
                ));
            }
        }
        out.join("\n")
    }

    fn boxes(&self, _to: &Boxes) -> Element {
        let mut children = Vec::new();
        for (label, value) in self.said() {
            children.push(Element::Text {
                role: TypeRole::Body,
                lines: vec![Line::new()
                    .push(Tone::Muted, format!("{label}: "))
                    .plain(value)],
                wrap: true,
            });
        }
        if let Some((heading, list)) = self.acts.as_ref().filter(|(_, a)| !a.is_empty()) {
            children.push(Element::Text {
                role: TypeRole::Label,
                lines: vec![Line::new().push(Tone::Muted, heading)],
                wrap: false,
            });
            for act in list {
                children.push(Element::Text {
                    role: TypeRole::Body,
                    lines: vec![Line::new()
                        .push(Tone::Strong, act.keys.label(Glyphs::Unicode))
                        .plain(" ")
                        .plain(&act.does)],
                    wrap: true,
                });
            }
        }
        Element::Stack {
            axis: Axis::Vertical,
            gap: Space::Sm,
            align: Align::Stretch,
            wrap: false,
            children,
        }
    }
}

/// A compact status ribbon along the top of a run screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Ribbon {
    pub title: String,
    pub state: String,
    pub tone: Tone,
    pub edge: String,
}

impl Piece for Ribbon {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let line = Line::new()
            .push(Tone::Strong, &self.title)
            .plain("  ")
            .push(self.tone, &self.state)
            .plain("  ")
            .push(Tone::Muted, &self.edge);
        vec![to.cut(&line)]
    }

    fn markup(&self, _to: &Markup) -> String {
        format!("**{}** - {} ({})", self.title, self.state, self.edge)
    }

    fn boxes(&self, _to: &Boxes) -> Element {
        let mark = match self.tone {
            Tone::Done => Mark::Done,
            Tone::Running => Mark::Running,
            Tone::NeedsYou => Mark::NeedsYou,
            Tone::Caution => Mark::Caution,
            Tone::Failed => Mark::Failed,
            _ => Mark::Absent,
        };
        Element::Status {
            mark,
            label: format!("{} · {} · {}", self.title, self.state, self.edge),
        }
    }
}

/// A single row in a run's node table.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRow {
    pub id: String,
    pub status: String,
    pub tone: Tone,
    pub elapsed: String,
    pub pointed: bool,
}

/// A list of workflow nodes and their status.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRows {
    pub rows: Vec<NodeRow>,
}

impl Piece for NodeRows {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let widest = self
            .rows
            .iter()
            .map(|r| cell_width(&r.id))
            .max()
            .unwrap_or(0)
            .max(MIN_NODE_ID_WIDTH);
        let pointer = match to.glyphs {
            Glyphs::Unicode => "▸ ",
            Glyphs::Ascii => "> ",
        };
        self.rows
            .iter()
            .map(|r| {
                let pad = " ".repeat(widest.saturating_sub(cell_width(&r.id)) + NODE_COL_GAP);
                let lead = if r.pointed { pointer } else { INDENT };
                let mut line = to.cut(
                    &Line::new()
                        .push(if r.pointed { Tone::Strong } else { Tone::Plain }, lead)
                        .push(Tone::Strong, format!("{}{pad}", r.id))
                        .push(r.tone, &r.status)
                        .plain("  ")
                        .push(Tone::Muted, &r.elapsed),
                );
                if r.pointed {
                    line = line.filled(Fill::Selection);
                }
                line
            })
            .collect()
    }

    fn markup(&self, _to: &Markup) -> String {
        self.rows
            .iter()
            .map(|r| format!("- `{}`: {} ({})", r.id, r.status, r.elapsed))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let pointer_idx = self.rows.iter().position(|r| r.pointed);
        let items: Vec<Element> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let mut line = Line::new()
                    .push(Tone::Strong, &r.id)
                    .plain("  ")
                    .push(r.tone, &r.status)
                    .plain("  ")
                    .push(Tone::Muted, &r.elapsed);
                if r.pointed {
                    line = line.filled(Fill::Selection);
                }
                Element::Pick {
                    part: to.part(&format!("node-{i}")),
                    label: format!("{} ({})", r.id, r.status),
                    selected: r.pointed,
                    content: Box::new(Element::Text {
                        role: TypeRole::Body,
                        lines: vec![line],
                        wrap: false,
                    }),
                }
            })
            .collect();
        Element::List {
            part: to.part("nodes"),
            label: "Nodes".into(),
            sight: pointer_idx.map_or(BoxSight::Start, BoxSight::Pointer),
            items,
        }
    }
}

/// One run entry in a grouped runs list.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEntry {
    pub handle: String,
    pub mode: String,
    pub furrow: Vec<FurrowStep>,
    pub summary: String,
    pub age: String,
    pub pointed: bool,
}

/// Grouped list of runs laying itself out via [`LaysRegion`] to keep the pointed run in sight.
#[derive(Debug, Clone, PartialEq)]
pub struct Runs {
    pub groups: Vec<(String, Vec<RunEntry>)>,
}

impl Runs {
    fn flat_rows(&self, to: &Cells) -> (Vec<Line>, Option<usize>) {
        let mut out = Vec::new();
        let mut pointer = None;
        for (heading, entries) in &self.groups {
            for line in Heading::new(heading.as_str()).cells(to) {
                out.push(line);
            }
            for e in entries {
                let furrow_cells = Cells {
                    width: surco_core::Width::exact(INLINE_FURROW_WIDTH),
                    glyphs: to.glyphs,
                    motion: to.motion,
                    letters: to.letters,
                };
                let furrow = Furrow::new(e.furrow.clone()).cells(&furrow_cells);
                let furrow_str = furrow.first().map(Line::text).unwrap_or_default();
                let mut line = to.cut(
                    &Line::new()
                        .plain(INDENT)
                        .push(Tone::Strong, &e.handle)
                        .plain("  ")
                        .push(Tone::Muted, &e.mode)
                        .plain("  ")
                        .plain(furrow_str)
                        .plain("  ")
                        .plain(&e.summary)
                        .plain("  ")
                        .push(Tone::Muted, &e.age),
                );
                if e.pointed {
                    pointer = Some(out.len());
                    line = line.filled(Fill::Selection);
                }
                out.push(line);
            }
        }
        (out, pointer)
    }
}

impl Piece for Runs {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        self.flat_rows(to).0
    }

    fn markup(&self, _to: &Markup) -> String {
        let mut out = Vec::new();
        for (heading, entries) in &self.groups {
            out.push(format!("### {heading}"));
            for e in entries {
                out.push(format!(
                    "- `{}` ({}) - {} ({})",
                    e.handle, e.mode, e.summary, e.age
                ));
            }
            out.push(String::new());
        }
        out.join("\n").trim_end().to_string()
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let furrow_cells = Cells::unicode(INLINE_FURROW_WIDTH);
        let mut children = Vec::new();
        for (g_idx, (heading, entries)) in self.groups.iter().enumerate() {
            children.push(Element::Text {
                role: TypeRole::Label,
                lines: vec![Line::new().push(Tone::Muted, heading)],
                wrap: false,
            });
            let mut pointer_idx = None;
            let mut items = Vec::with_capacity(entries.len());
            for (e_idx, e) in entries.iter().enumerate() {
                if e.pointed {
                    pointer_idx = Some(e_idx);
                }
                let furrow_line = Furrow::new(e.furrow.clone())
                    .cells(&furrow_cells)
                    .into_iter()
                    .next();
                let mut line = Line::new()
                    .push(
                        if e.pointed { Tone::Strong } else { Tone::Plain },
                        &e.handle,
                    )
                    .plain("  ")
                    .push(Tone::Muted, &e.mode);
                if let Some(fline) = furrow_line.filter(|l| !l.text().trim().is_empty()) {
                    line = line.plain("  ").then(fline);
                }
                line = line
                    .plain("  ")
                    .plain(&e.summary)
                    .plain("  ")
                    .push(Tone::Muted, &e.age);
                if e.pointed {
                    line = line.filled(Fill::Selection);
                }
                items.push(Element::Pick {
                    part: to.part(&format!("run-{g_idx}-{e_idx}")),
                    label: format!("{} ({})", e.handle, e.mode),
                    selected: e.pointed,
                    content: Box::new(Element::Text {
                        role: TypeRole::Body,
                        lines: vec![line],
                        wrap: true,
                    }),
                });
            }
            children.push(Element::List {
                part: to.part(&format!("group-{g_idx}")),
                label: heading.clone(),
                sight: pointer_idx.map_or(BoxSight::Start, BoxSight::Pointer),
                items,
            });
        }
        Element::Stack {
            axis: Axis::Vertical,
            gap: Space::Sm,
            align: Align::Stretch,
            wrap: false,
            children,
        }
    }

    fn lays_region(&self) -> Option<&dyn LaysRegion> {
        Some(self)
    }
}

impl LaysRegion for Runs {
    fn lay(&self, to: &Cells, within: &Within<'_>) -> Paned {
        let (rows, pointer) = self.flat_rows(to);
        window_rows(to, &rows, within.rows, within.sight, pointer)
    }
}

/// Interactive review desk with side rail or narrow strip, styled [`Doc`] body
/// pane, and bottom-pinned prompt foot via [`LaysRegion`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlanDesk {
    pub title: String,
    pub beside: bool,
    pub rail: Vec<(String, bool)>,
    pub body: Doc,
    pub scroll: usize,
    pub foot_prompt: String,
}

impl PlanDesk {
    fn rail_dimensions(&self, total_width: usize) -> (usize, usize) {
        let max_rail = total_width.saturating_sub(DESK_DIVIDER_WIDTH + DESK_CARD_MIN_WIDTH);
        let rail_width = (total_width * DESK_RAIL_RATIO_NUM / DESK_RAIL_RATIO_DEN)
            .clamp(DESK_RAIL_MIN_WIDTH, DESK_RAIL_MAX_WIDTH)
            .min(max_rail);
        let card_width = total_width
            .saturating_sub(rail_width + DESK_DIVIDER_WIDTH)
            .max(1);
        (rail_width, card_width)
    }

    fn render_card_lines(&self, to: &Cells, card_width: usize) -> Vec<Line> {
        let card_cells = to.with_width(surco_core::Width::exact(card_width.max(1)));
        std::iter::once(card_cells.cut(&Line::new().push(Tone::Strong, &self.title)))
            .chain(self.body.cells(&card_cells).into_iter().skip(self.scroll))
            .collect()
    }

    fn render_side_by_side_rows(&self, to: &Cells, total_width: usize) -> (Vec<Line>, usize) {
        let (rail_width, card_width) = self.rail_dimensions(total_width);
        let divider = match to.glyphs {
            Glyphs::Unicode => " │ ",
            Glyphs::Ascii => " | ",
        };
        let active_mark = match to.glyphs {
            Glyphs::Unicode => "▸ ",
            Glyphs::Ascii => "> ",
        };

        let rail_lines: Vec<Line> = self
            .rail
            .iter()
            .map(|(item, active)| {
                let prefix = if *active { active_mark } else { INDENT };
                let tone = if *active { Tone::Strong } else { Tone::Muted };
                let raw = to.normalize(Line::new().push(tone, format!("{prefix}{item}")));
                let mut padded = pad_or_cut_line(&raw, rail_width, to.glyphs);
                if *active {
                    padded = padded.filled(Fill::Selection);
                }
                padded
            })
            .collect();

        let card_lines = self.render_card_lines(to, card_width);
        let total_rows = rail_lines.len().max(card_lines.len());
        let blank_rail = Line::new().plain(" ".repeat(rail_width));
        let mut merged = Vec::with_capacity(total_rows);
        for row_idx in 0..total_rows {
            let left = rail_lines
                .get(row_idx)
                .cloned()
                .unwrap_or_else(|| blank_rail.clone());
            let right = card_lines.get(row_idx).cloned().unwrap_or_default();
            let combined = left.push(Tone::Muted, divider).then(right);
            merged.push(to.cut(&combined));
        }
        (merged, card_lines.len())
    }

    fn render_narrow_strip(&self, to: &Cells) -> Line {
        if self.rail.is_empty() {
            return Line::new();
        }
        let total_width = to.width.cells().max(1);
        let active_idx = self.rail.iter().position(|(_, a)| *a).unwrap_or(0);
        let sep_text = to.glyphs.spaced_sep();
        let left_more = match to.glyphs {
            Glyphs::Unicode => "‹ ",
            Glyphs::Ascii => "< ",
        };
        let right_more = match to.glyphs {
            Glyphs::Unicode => " ›",
            Glyphs::Ascii => " >",
        };
        let sep_w = cell_width(&sep_text);
        let left_w = cell_width(left_more);
        let right_w = cell_width(right_more);

        let labels: Vec<String> = self
            .rail
            .iter()
            .enumerate()
            .map(|(idx, (raw, _))| {
                let folded = to.text(raw);
                if idx == active_idx {
                    format!("[{folded}]")
                } else {
                    folded.into_owned()
                }
            })
            .collect();
        let widths: Vec<usize> = labels.iter().map(|s| cell_width(s)).collect();

        let mut start = active_idx;
        let mut end = active_idx;
        let mut content_w = widths.get(active_idx).copied().unwrap_or(0);

        loop {
            let mut grew = false;
            if end + 1 < labels.len() {
                let cand_w = content_w + sep_w + widths.get(end + 1).copied().unwrap_or(0);
                let chrome_w =
                    usize::from(start > 0) * left_w + usize::from(end + 2 < labels.len()) * right_w;
                if cand_w + chrome_w <= total_width {
                    end += 1;
                    content_w = cand_w;
                    grew = true;
                }
            }
            if start > 0 {
                let cand_w = content_w + sep_w + widths.get(start - 1).copied().unwrap_or(0);
                let chrome_w = usize::from(start - 1 > 0) * left_w
                    + usize::from(end + 1 < labels.len()) * right_w;
                if cand_w + chrome_w <= total_width {
                    start -= 1;
                    content_w = cand_w;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }

        let mut strip = Line::new();
        if start > 0 {
            strip = strip.push(Tone::Muted, left_more);
        }
        for idx in start..=end {
            if idx > start {
                strip = strip.push(Tone::Muted, sep_text.as_str());
            }
            if let Some(label) = labels.get(idx) {
                if idx == active_idx {
                    strip = strip.push_filled(Tone::Strong, Fill::Selection, label.as_str());
                } else {
                    strip = strip.push(Tone::Muted, label.as_str());
                }
            }
        }
        if end + 1 < labels.len() {
            strip = strip.push(Tone::Muted, right_more);
        }
        to.cut(&strip)
    }

    fn render_narrow_rows(&self, to: &Cells) -> Vec<Line> {
        let mut rows = Vec::new();
        if !self.rail.is_empty() {
            rows.push(self.render_narrow_strip(to));
        }
        rows.extend(self.render_card_lines(to, to.width.cells()));
        rows
    }

    fn render_foot_lines(&self, to: &Cells) -> Vec<Line> {
        to.wrap_unbroken(&self.foot_prompt, to.width.cells().max(1))
            .into_iter()
            .map(|part| Line::new().push(Tone::Running, part))
            .collect()
    }
}

impl Piece for PlanDesk {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let mut out = if self.beside && !self.rail.is_empty() {
            self.render_side_by_side_rows(to, to.width.cells()).0
        } else {
            self.render_narrow_rows(to)
        };
        out.push(Line::new());
        out.extend(self.render_foot_lines(to));
        out
    }

    fn markup(&self, to: &Markup) -> String {
        let mut out = vec![format!("## {}", self.title)];
        let body_md = self.body.markup(to);
        if !body_md.is_empty() {
            out.push(body_md);
        }
        out.push(String::new());
        out.push(format!("> {}", self.foot_prompt));
        out.join("\n")
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let card = Element::Stack {
            axis: Axis::Vertical,
            gap: Space::Sm,
            align: Align::Stretch,
            wrap: false,
            children: vec![
                Element::Text {
                    role: TypeRole::Title1,
                    lines: vec![Line::new().push(Tone::Strong, &self.title)],
                    wrap: true,
                },
                self.body.boxes(&to.within("card")),
            ],
        };

        let main = if self.rail.is_empty() {
            card
        } else {
            let active_idx = self.rail.iter().position(|(_, a)| *a).unwrap_or(0);
            let rail_items: Vec<Element> = self
                .rail
                .iter()
                .enumerate()
                .map(|(i, (item, active))| {
                    let mut line =
                        Line::new().push(if *active { Tone::Strong } else { Tone::Muted }, item);
                    if *active {
                        line = line.filled(Fill::Selection);
                    }
                    let label = if item.trim().is_empty() {
                        format!("Place {}", i + 1)
                    } else {
                        item.clone()
                    };
                    Element::Pick {
                        part: to.part(&format!("place-{i}")),
                        label,
                        selected: *active,
                        content: Box::new(Element::Text {
                            role: TypeRole::Body,
                            lines: vec![line],
                            wrap: false,
                        }),
                    }
                })
                .collect();
            if self.beside {
                let rail = Element::List {
                    part: to.part("rail"),
                    label: "Places".into(),
                    sight: BoxSight::Pointer(active_idx),
                    items: rail_items,
                };
                Element::Stack {
                    axis: Axis::Horizontal,
                    gap: Space::Md,
                    align: Align::Start,
                    wrap: false,
                    children: vec![rail, card],
                }
            } else {
                let strip = Element::Scroll {
                    part: to.part("strip"),
                    label: "Places".into(),
                    sight: BoxSight::Pointer(active_idx),
                    child: Box::new(Element::Stack {
                        axis: Axis::Horizontal,
                        gap: Space::Sm,
                        align: Align::Center,
                        wrap: false,
                        children: rail_items,
                    }),
                };
                Element::Stack {
                    axis: Axis::Vertical,
                    gap: Space::Sm,
                    align: Align::Stretch,
                    wrap: false,
                    children: vec![strip, card],
                }
            }
        };

        Element::Stack {
            axis: Axis::Vertical,
            gap: Space::Md,
            align: Align::Stretch,
            wrap: false,
            children: vec![
                main,
                Element::Text {
                    role: TypeRole::Body,
                    lines: vec![Line::new().push(Tone::Running, &self.foot_prompt)],
                    wrap: true,
                },
            ],
        }
    }

    fn lays_region(&self) -> Option<&dyn LaysRegion> {
        Some(self)
    }
}

impl LaysRegion for PlanDesk {
    fn lay(&self, to: &Cells, within: &Within<'_>) -> Paned {
        let total_width = to.width.cells();
        let foot_lines = self.render_foot_lines(to);
        let foot_rows = foot_lines.len().min(within.rows.max(1));
        if within.rows <= foot_rows {
            return Paned {
                lines: foot_lines.into_iter().take(within.rows).collect(),
                caret: None,
                laid: Laid::new(self.scroll, foot_rows, 0),
            };
        }
        let sep = usize::from(!within.close);
        let body_budget = within.rows.saturating_sub(foot_rows + sep);

        let (mut out, kept, hidden) = if self.beside && !self.rail.is_empty() {
            let (merged, card_len) = self.render_side_by_side_rows(to, total_width);
            let kept = merged.len().min(body_budget);
            let hidden = card_len.saturating_sub(kept);
            (
                merged.into_iter().take(kept).collect::<Vec<_>>(),
                kept,
                hidden,
            )
        } else {
            let all_body = self.render_narrow_rows(to);
            let kept = all_body.len().min(body_budget);
            let hidden = all_body.len().saturating_sub(kept);
            (
                all_body.into_iter().take(kept).collect::<Vec<_>>(),
                kept,
                hidden,
            )
        };

        // Pin the decision foot at the bottom edge of the region.
        while out.len() + foot_rows < within.rows {
            out.push(Line::new());
        }
        out.extend(foot_lines);
        Paned {
            lines: out,
            caret: None,
            laid: Laid::new(self.scroll, kept, hidden),
        }
    }
}

fn pad_or_cut_line(line: &Line, target_width: usize, glyphs: Glyphs) -> Line {
    let clipped = line.clone().cut(target_width, glyphs);
    let current = cell_width(&clipped.text());
    if current < target_width {
        clipped.plain(" ".repeat(target_width - current))
    } else {
        clipped
    }
}

/// One row inside a [`NumberedCode`] snippet: either a source line carrying its
/// original 1-based line number, or an unnumbered folded helper placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeRow {
    Source {
        /// Original 1-based line number in the file or snippet.
        number: usize,
        /// Line text as written.
        text: String,
        /// Whether a note passage covers this line.
        marked: bool,
    },
    Folded {
        /// Summary row (for example `fn helper() { ... 4 lines }`) with no line number.
        summary: String,
    },
}

/// Inline note rendered directly beneath the last line of its passage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineNote {
    /// 1-based line number after which this note appears.
    pub after_line: usize,
    /// Human author label (for example `your note` or `alice's note`).
    pub author_label: String,
    /// Note text.
    pub text: String,
}

/// Numbered source or proof snippet that emits identical 1-based line numbers
/// in both terminal cells and GitHub-Flavored Markdown, supports folded helper
/// bodies without renumbering subsequent lines, marks noted lines with a
/// distinct bar glyph, and places inline notes beneath the last line of each
/// passage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberedCode {
    pub path: String,
    pub caption: Option<String>,
    pub rows: Vec<CodeRow>,
    pub total_lines: usize,
    pub cut_note: Option<String>,
    pub inline_notes: Vec<InlineNote>,
}

impl NumberedCode {
    fn number_width(&self) -> usize {
        self.rows
            .iter()
            .filter_map(|r| match r {
                CodeRow::Source { number, .. } => Some(*number),
                CodeRow::Folded { .. } => None,
            })
            .max()
            .unwrap_or(1)
            .to_string()
            .len()
    }

    fn format_row(&self, row: &CodeRow, width: usize, glyphs: Glyphs) -> String {
        let bar = match (row, glyphs) {
            (CodeRow::Source { marked: true, .. }, Glyphs::Unicode) => "┃",
            (CodeRow::Source { marked: true, .. }, Glyphs::Ascii) => "#",
            (CodeRow::Source { marked: false, .. }, Glyphs::Unicode) => "│",
            (CodeRow::Source { marked: false, .. }, Glyphs::Ascii) => "|",
            (CodeRow::Folded { .. }, Glyphs::Unicode) => "·",
            (CodeRow::Folded { .. }, Glyphs::Ascii) => ".",
        };
        match row {
            CodeRow::Source { number, text, .. } => {
                format!("{number:>width$} {bar} {text}")
            }
            CodeRow::Folded { summary } => {
                let blank = " ".repeat(width);
                format!("{blank} {bar} {summary}")
            }
        }
    }
}

impl Piece for NumberedCode {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let width = self.number_width();
        let mut out = Vec::new();
        let mut header = Line::new().push(Tone::Strong, &self.path);
        if let Some(caption) = &self.caption {
            header = header.plain(": ").push(Tone::Muted, caption);
        }
        out.push(to.cut(&header));
        for row in &self.rows {
            let formatted = self.format_row(row, width, to.glyphs);
            let tone = match row {
                CodeRow::Source { marked: true, .. } => Tone::Strong,
                CodeRow::Source { marked: false, .. } => Tone::Plain,
                CodeRow::Folded { .. } => Tone::Muted,
            };
            out.push(to.cut(&Line::new().plain(INDENT).push(tone, formatted)));
            if let CodeRow::Source { number, .. } = row {
                for note in self.inline_notes.iter().filter(|n| n.after_line == *number) {
                    let prefix = " ".repeat(width + 3);
                    out.push(to.cut(&Line::new().plain(INDENT).plain(prefix).push(
                        Tone::Caution,
                        format!("[{}] {}", note.author_label, note.text),
                    )));
                }
            }
        }
        if let Some(cut) = &self.cut_note {
            out.push(to.cut(&Line::new().plain(INDENT).push(Tone::Muted, cut)));
        }
        out
    }

    fn markup(&self, _to: &Markup) -> String {
        let width = self.number_width();
        let mut out = Vec::new();
        match &self.caption {
            Some(caption) => out.push(format!("`{}`: {caption}", self.path)),
            None => out.push(format!("`{}`", self.path)),
        }
        let lang = surco_core::code::fence(&self.path);
        let mut body = Vec::new();
        for row in &self.rows {
            body.push(self.format_row(row, width, Glyphs::Unicode));
            if let CodeRow::Source { number, .. } = row {
                for note in self.inline_notes.iter().filter(|n| n.after_line == *number) {
                    let prefix = " ".repeat(width + 3);
                    body.push(format!("{prefix}[{}] {}", note.author_label, note.text));
                }
            }
        }
        out.push(format!("```{lang}\n{}\n```", body.join("\n")));
        if let Some(cut) = &self.cut_note {
            out.push(format!("_{cut}_"));
        }
        out.join("\n\n")
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let scoped = to.within(&format!("code-{}", self.path));
        let mut box_lines = Vec::with_capacity(self.rows.len());
        let mut raw_source = Vec::new();
        for (idx, row) in self.rows.iter().enumerate() {
            match row {
                CodeRow::Source {
                    number,
                    text,
                    marked,
                } => {
                    raw_source.push(text.as_str());
                    let under_notes: Vec<Line> = self
                        .inline_notes
                        .iter()
                        .filter(|n| n.after_line == *number)
                        .map(|n| {
                            Line::new()
                                .push(Tone::Caution, format!("[{}] {}", n.author_label, n.text))
                        })
                        .collect();
                    let under = (!under_notes.is_empty()).then(|| {
                        Box::new(Element::Text {
                            role: TypeRole::Body,
                            lines: under_notes,
                            wrap: true,
                        })
                    });
                    box_lines.push(BoxCodeLine {
                        line: Line::new()
                            .push(if *marked { Tone::Strong } else { Tone::Plain }, text),
                        number: u32::try_from(*number).ok(),
                        base: None,
                        head: None,
                        role: CodeLineRole::Context,
                        marked: *marked,
                        part: Some(scoped.part(&format!("line-{number}-{idx}"))),
                        under,
                    });
                }
                CodeRow::Folded { summary } => {
                    box_lines.push(BoxCodeLine {
                        line: Line::new().push(Tone::Muted, summary),
                        number: None,
                        base: None,
                        head: None,
                        role: CodeLineRole::Folded,
                        marked: false,
                        part: None,
                        under: None,
                    });
                }
            }
        }
        let fence = surco_core::code::fence(&self.path);
        let code_el = Element::Code {
            part: scoped.part("body"),
            title: Some(self.path.clone()),
            caption: self.caption.clone(),
            copy_text: Some(raw_source.join("\n")),
            language: (!fence.is_empty()).then(|| fence.to_string()),
            lines: box_lines,
            fold_after: None,
        };
        if let Some(cut) = &self.cut_note {
            Element::Stack {
                axis: Axis::Vertical,
                gap: Space::Sm,
                align: Align::Stretch,
                wrap: false,
                children: vec![
                    code_el,
                    Element::Text {
                        role: TypeRole::Body,
                        lines: vec![Line::new().push(Tone::Muted, cut)],
                        wrap: true,
                    },
                ],
            }
        } else {
            code_el
        }
    }
}

/// A 1-based numbered list piece (`1. ...`, `2. ...`) guaranteeing identical
/// item numbers across terminal cells and Markdown so passages match everywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberedList {
    pub items: Vec<String>,
}

impl Piece for NumberedList {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        self.items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                to.cut(
                    &Line::new()
                        .plain(INDENT)
                        .push(Tone::Muted, format!("{}. ", idx + 1))
                        .plain(item),
                )
            })
            .collect()
    }

    fn markup(&self, _to: &Markup) -> String {
        self.items
            .iter()
            .enumerate()
            .map(|(idx, item)| format!("{}. {item}", idx + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn boxes(&self, _to: &Boxes) -> Element {
        Element::Stack {
            axis: Axis::Vertical,
            gap: Space::Sm,
            align: Align::Stretch,
            wrap: false,
            children: self
                .items
                .iter()
                .enumerate()
                .map(|(idx, item)| Element::Text {
                    role: TypeRole::Body,
                    lines: vec![Line::new()
                        .push(Tone::Muted, format!("{}. ", idx + 1))
                        .plain(item)],
                    wrap: true,
                })
                .collect(),
        }
    }
}

/// Convenience helper for creating a plowed furrow step.
#[must_use]
pub const fn plowed_step(mark: Mark) -> FurrowStep {
    FurrowStep {
        plow: Plow::Plowed,
        mark,
        rank: DEFAULT_FURROW_RANK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ribbon_boxes_maps_tone_to_matching_mark() {
        let boxes = Boxes::default();
        for (tone, expected) in [
            (Tone::Done, Mark::Done),
            (Tone::Running, Mark::Running),
            (Tone::NeedsYou, Mark::NeedsYou),
            (Tone::Caution, Mark::Caution),
            (Tone::Failed, Mark::Failed),
            (Tone::Muted, Mark::Absent),
        ] {
            let ribbon = Ribbon {
                title: "run R-1".into(),
                state: "state".into(),
                tone,
                edge: "1/1".into(),
            };
            match ribbon.boxes(&boxes) {
                Element::Status { mark, .. } => assert_eq!(mark, expected),
                other => panic!("expected Element::Status, got {other:?}"),
            }
        }
    }

    #[test]
    fn runs_boxes_preserves_mode_furrow_and_selection_state() {
        let runs = Runs {
            groups: vec![(
                "needs you".into(),
                vec![RunEntry {
                    handle: "R-1".into(),
                    mode: "fragua".into(),
                    furrow: vec![plowed_step(Mark::Done), plowed_step(Mark::NeedsYou)],
                    summary: "Ship feature".into(),
                    age: "rev 2".into(),
                    pointed: true,
                }],
            )],
        };
        let el = runs.boxes(&Boxes::default());
        let debug = format!("{el:?}");
        assert!(debug.contains("fragua"));
        assert!(debug.contains("selected: true"));
        assert!(debug.contains("Selection"));
    }

    #[test]
    fn numbered_code_boxes_emits_code_element_with_path_caption_notes_and_cut_note() {
        let code = NumberedCode {
            path: "src/lib.rs".into(),
            caption: Some("Add helper".into()),
            rows: vec![
                CodeRow::Source {
                    number: 1,
                    text: "pub fn run() {}".into(),
                    marked: true,
                },
                CodeRow::Folded {
                    summary: "fn helper() { ... 3 lines }".into(),
                },
            ],
            total_lines: 25,
            cut_note: Some("showing lines 1..20 of 25".into()),
            inline_notes: vec![InlineNote {
                after_line: 1,
                author_label: "your note".into(),
                text: "Keep signature small".into(),
            }],
        };
        let el = code.boxes(&Boxes::default());
        let debug = format!("{el:?}");
        assert!(debug.contains("src/lib.rs"));
        assert!(debug.contains("Add helper"));
        assert!(debug.contains("Keep signature small"));
        assert!(debug.contains("showing lines 1..20 of 25"));
    }

    #[test]
    fn plan_desk_boxes_and_lay_render_rail_strip_wrapping_and_pinned_foot() {
        let body_doc = Doc::new().with(surco_core::components::Prose::new(
            "Check guard first before modifying parser state across multiple wrapped columns.",
        ));
        let wide = PlanDesk {
            title: "Plan review".into(),
            beside: true,
            rail: vec![("the change".into(), true), ("1. task".into(), false)],
            body: body_doc.clone(),
            scroll: 0,
            foot_prompt: "1. approve".into(),
        };
        let wide_el = wide.boxes(&Boxes::default());
        let wide_dbg = format!("{wide_el:?}");
        assert!(wide_dbg.contains("List"));
        assert!(wide_dbg.contains("the change"));

        let screen = surco_core::Screen::new(surco_core::Region::new(Doc::new().with(wide)));
        let rendered = screen.cells(&Cells::unicode(120), 12);
        let text: String = rendered
            .lines
            .iter()
            .map(Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("the change"));
        assert!(text.contains("│"));
        assert!(text.contains("Check guard first"));
        assert!(
            rendered
                .lines
                .last()
                .is_some_and(|l| l.text().contains("1. approve")),
            "foot prompt must stay pinned at the bottom row"
        );

        // Narrow mode (`beside: false`) windows the active place into view and emits Scroll(Horizontal).
        let narrow = PlanDesk {
            title: "Plan review".into(),
            beside: false,
            rail: vec![
                ("the change".into(), false),
                ("1. task-alpha".into(), false),
                ("2. task-beta".into(), false),
                ("decided for you [d]".into(), false),
                ("findings (3) [f] !".into(), true),
            ],
            body: body_doc,
            scroll: 0,
            foot_prompt: "1. approve".into(),
        };
        let narrow_el = narrow.boxes(&Boxes::default());
        assert!(format!("{narrow_el:?}").contains("Scroll"));
        let narrow_screen =
            surco_core::Screen::new(surco_core::Region::new(Doc::new().with(narrow)));
        let narrow_rendered = narrow_screen.cells(&Cells::unicode(60), 12);
        let first_row = narrow_rendered
            .lines
            .first()
            .map(Line::text)
            .unwrap_or_default();
        assert!(
            first_row.contains("[findings (3) [f] !]"),
            "narrow strip must window around active place, got: {first_row:?}"
        );
        assert!(
            first_row.contains('‹'),
            "narrow strip must show left overflow marker when earlier places are off-screen: {first_row:?}"
        );
    }
}
