//! Yunta product-specific Surco pieces implementing [`surco_core::Piece`] and
//! [`surco_core::LaysRegion`] directly without shadowing Surco types.

use surco_core::width::{cell_width, wrap_unbroken, INDENT};
use surco_core::{
    window_rows, Align, Axis, Binding, Boxes, Cells, ColumnAlign, Doc, Element, Furrow, FurrowStep,
    Glyphs, Heading, Laid, LaysRegion, Line, Mark, Markup, Paned, Piece, Plow, Space, TableColumn,
    Tone, Within,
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
        Element::Status {
            mark: Mark::Running,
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
        self.rows
            .iter()
            .map(|r| {
                let pad = " ".repeat(widest.saturating_sub(cell_width(&r.id)) + NODE_COL_GAP);
                to.cut(
                    &Line::new()
                        .plain(INDENT)
                        .push(Tone::Strong, format!("{}{pad}", r.id))
                        .push(r.tone, &r.status)
                        .plain("  ")
                        .push(Tone::Muted, &r.elapsed),
                )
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

    fn boxes(&self, _to: &Boxes) -> Element {
        Element::Table {
            columns: vec![
                TableColumn {
                    title: "Node".into(),
                    align: ColumnAlign::Left,
                },
                TableColumn {
                    title: "Status".into(),
                    align: ColumnAlign::Left,
                },
                TableColumn {
                    title: "Elapsed".into(),
                    align: ColumnAlign::Right,
                },
            ],
            show_head: true,
            labelled_facts: false,
            rows: self
                .rows
                .iter()
                .map(|r| {
                    vec![
                        Line::new().push(Tone::Strong, &r.id),
                        Line::new().push(r.tone, &r.status),
                        Line::new().push(Tone::Muted, &r.elapsed),
                    ]
                })
                .collect(),
            accessible_only: false,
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
                let furrow = Furrow::new(e.furrow.clone()).cells(to);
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

    fn boxes(&self, _to: &Boxes) -> Element {
        let mut children = Vec::new();
        for (heading, entries) in &self.groups {
            children.push(Element::Text {
                role: TypeRole::Label,
                lines: vec![Line::new().push(Tone::Muted, heading)],
                wrap: false,
            });
            for e in entries {
                children.push(Element::Text {
                    role: TypeRole::Body,
                    lines: vec![Line::new()
                        .push(
                            if e.pointed { Tone::Strong } else { Tone::Plain },
                            &e.handle,
                        )
                        .plain(" ")
                        .plain(&e.summary)
                        .plain(" ")
                        .push(Tone::Muted, &e.age)],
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

/// Interactive review desk with rail, body pane, and pinned prompt foot via [`LaysRegion`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlanDesk {
    pub title: String,
    pub rail: Vec<(String, bool)>,
    pub body: Vec<String>,
    pub foot_prompt: String,
}

impl Piece for PlanDesk {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let mut out = vec![to.cut(&Line::new().push(Tone::Strong, &self.title))];
        for (item, active) in &self.rail {
            let mut l = to.cut(
                &Line::new()
                    .plain(INDENT)
                    .push(if *active { Tone::Strong } else { Tone::Muted }, item),
            );
            if *active {
                l = l.filled(Fill::Selection);
            }
            out.push(l);
        }
        out.push(Line::new());
        for row in &self.body {
            out.push(to.cut(&Line::new().plain(row)));
        }
        out.push(Line::new());
        for part in wrap_unbroken(&self.foot_prompt, to.width.cells()) {
            out.push(Line::new().push(Tone::Running, part));
        }
        out
    }

    fn markup(&self, _to: &Markup) -> String {
        let mut out = vec![format!("## {}", self.title)];
        out.extend(self.body.iter().cloned());
        out.push(String::new());
        out.push(format!("> {}", self.foot_prompt));
        out.join("\n")
    }

    fn boxes(&self, _to: &Boxes) -> Element {
        Element::Stack {
            axis: Axis::Vertical,
            gap: Space::Md,
            align: Align::Stretch,
            wrap: false,
            children: vec![
                Element::Text {
                    role: TypeRole::Title1,
                    lines: vec![Line::new().push(Tone::Strong, &self.title)],
                    wrap: true,
                },
                Element::Text {
                    role: TypeRole::Body,
                    lines: self.body.iter().map(|b| Line::new().plain(b)).collect(),
                    wrap: true,
                },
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
        let foot_lines: Vec<Line> = wrap_unbroken(&self.foot_prompt, to.width.cells())
            .into_iter()
            .map(|part| Line::new().push(Tone::Running, part))
            .collect();
        let foot_rows = foot_lines.len().min(within.rows.max(1));
        if within.rows <= foot_rows {
            return Paned {
                lines: foot_lines.into_iter().take(within.rows).collect(),
                caret: None,
                laid: Laid::new(0, foot_rows, self.body.len()),
            };
        }
        let sep = usize::from(!within.close);
        let body_budget = within.rows.saturating_sub(foot_rows + sep);
        let all_body: Vec<Line> = std::iter::once(Line::new().push(Tone::Strong, &self.title))
            .chain(self.body.iter().map(|b| Line::new().plain(b)))
            .map(|l| to.cut(&l))
            .collect();
        let kept = all_body.len().min(body_budget);
        let hidden = all_body.len().saturating_sub(kept);
        let mut out: Vec<Line> = all_body.iter().take(kept).cloned().collect();
        if !within.close && out.len() + foot_rows < within.rows {
            out.push(Line::new());
        }
        out.extend(foot_lines);
        Paned {
            lines: out,
            caret: None,
            laid: Laid::new(0, kept, hidden),
        }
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

    fn boxes(&self, _to: &Boxes) -> Element {
        let width = self.number_width();
        let mut lines = Vec::new();
        for row in &self.rows {
            let formatted = self.format_row(row, width, Glyphs::Unicode);
            let tone = match row {
                CodeRow::Source { marked: true, .. } => Tone::Strong,
                CodeRow::Source { marked: false, .. } => Tone::Plain,
                CodeRow::Folded { .. } => Tone::Muted,
            };
            lines.push(Line::new().push(tone, formatted));
            if let CodeRow::Source { number, .. } = row {
                for note in self.inline_notes.iter().filter(|n| n.after_line == *number) {
                    lines.push(Line::new().push(
                        Tone::Caution,
                        format!("[{}] {}", note.author_label, note.text),
                    ));
                }
            }
        }
        Element::Text {
            role: TypeRole::Code,
            lines,
            wrap: false,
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

/// Builds a compact [`Doc`] demonstrating product pieces together.
#[must_use]
pub fn sample_ribbon_doc() -> Doc {
    Doc::new().with(Ribbon {
        title: "run R-1".into(),
        state: "running".into(),
        tone: Tone::Running,
        edge: "2/5".into(),
    })
}
