//! Reusable interactive Surco pieces with stable [`surco_core::PartId`] addressing across
//! Web, Desktop, and Terminal postures (`ActionBar`, `PickList`, `NamedField`,
//! `NamedTextArea`, and `NamedSelect`).

use surco_core::boxes::{Align, Axis, Boxes, Element, SelectOption};
use surco_core::components::TextArea;
use surco_core::markup::{self, Markup};
use surco_core::{Cells, Line, Piece, Selection, Stroke, Tone};
use surco_tokens::{Space, TypeRole};

/// One clickable action button inside an [`ActionBar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionButton {
    pub id: String,
    pub label: String,
    pub stroke: Stroke,
    pub primary: bool,
}

impl ActionButton {
    /// Creates a secondary action button with explicit part id, label, and shortcut stroke.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>, stroke: Stroke) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            stroke,
            primary: false,
        }
    }

    /// Marks this action button as primary/active.
    #[must_use]
    pub const fn primary(mut self, primary: bool) -> Self {
        self.primary = primary;
        self
    }
}

/// Horizontal bar of clickable action controls rendered as [`Element::Pick`] in
/// Web/Desktop boxes (so clicks always dispatch `Input::Pick(full_part_id)` and
/// never collide with screen-local keyboard shortcuts) and compact inline labels
/// in terminal cells.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionBar {
    pub buttons: Vec<ActionButton>,
}

impl ActionBar {
    /// Creates a new action bar from an iterator of buttons.
    #[must_use]
    pub fn new(buttons: impl IntoIterator<Item = ActionButton>) -> Self {
        Self {
            buttons: buttons.into_iter().collect(),
        }
    }
}

impl Piece for ActionBar {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        if self.buttons.is_empty() {
            return Vec::new();
        }
        let sep = to.glyphs.spaced_sep();
        let mut line = Line::new().plain("  ");
        for (idx, btn) in self.buttons.iter().enumerate() {
            if idx > 0 {
                line = line.push(Tone::Faint, sep.as_str());
            }
            let tone = if btn.primary {
                Tone::Strong
            } else {
                Tone::Muted
            };
            line = line.push(tone, format!("[{}]", to.text(&btn.label)));
        }
        vec![to.cut(&line)]
    }

    fn markup(&self, to: &Markup) -> String {
        let sep = to.glyphs().spaced_sep();
        self.buttons
            .iter()
            .map(|b| {
                if b.primary {
                    format!("**{}**", markup::plain_text(&b.label))
                } else {
                    markup::plain_text(&b.label)
                }
            })
            .collect::<Vec<_>>()
            .join(&sep)
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let children = self
            .buttons
            .iter()
            .map(|btn| Element::Pick {
                part: to.part(&btn.id),
                label: btn.label.clone(),
                selected: btn.primary,
                content: Box::new(Element::Text {
                    role: TypeRole::Label,
                    lines: vec![Line::new().push(
                        if btn.primary {
                            Tone::Strong
                        } else {
                            Tone::Plain
                        },
                        btn.label.as_str(),
                    )],
                    wrap: false,
                }),
            })
            .collect();
        Element::Stack {
            axis: Axis::Horizontal,
            gap: Space::Sm,
            align: Align::Center,
            wrap: true,
            children,
        }
    }
}

/// One selectable/clickable row inside a [`PickList`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickItem {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub selected: bool,
    pub tone: Tone,
}

impl PickItem {
    /// Creates a selectable row item.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
        selected: bool,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            detail: detail.into(),
            selected,
            tone: Tone::Plain,
        }
    }

    /// Sets the semantic tone of the row's detail text.
    #[must_use]
    pub const fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }
}

/// Vertical list of clickable [`Element::Pick`] rows preserving exact `PartId`s for focus restoration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickList {
    pub items: Vec<PickItem>,
}

impl PickList {
    /// Creates a new pick list.
    #[must_use]
    pub fn new(items: impl IntoIterator<Item = PickItem>) -> Self {
        Self {
            items: items.into_iter().collect(),
        }
    }
}

impl Piece for PickList {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let sep = to.glyphs.spaced_sep();
        self.items
            .iter()
            .map(|item| {
                let prefix = if item.selected {
                    format!("{} ", to.glyphs.pointer())
                } else {
                    "  ".to_string()
                };
                let mut line = Line::new()
                    .push(
                        if item.selected {
                            Tone::NeedsYou
                        } else {
                            Tone::Faint
                        },
                        prefix,
                    )
                    .push(
                        if item.selected {
                            Tone::Strong
                        } else {
                            Tone::Plain
                        },
                        to.text(&item.title).into_owned(),
                    );
                if !item.detail.is_empty() {
                    line = line
                        .push(Tone::Faint, sep.as_str())
                        .push(item.tone, to.text(&item.detail).into_owned());
                }
                to.cut(&line)
            })
            .collect()
    }

    fn markup(&self, _to: &Markup) -> String {
        self.items
            .iter()
            .map(|item| {
                if item.detail.is_empty() {
                    format!("- {}", markup::plain_text(&item.title))
                } else {
                    format!(
                        "- **{}** - {}",
                        markup::plain_text(&item.title),
                        markup::plain_text(&item.detail)
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let children = self
            .items
            .iter()
            .map(|item| {
                let mut row_line = Line::new().push(
                    if item.selected {
                        Tone::Strong
                    } else {
                        Tone::Plain
                    },
                    item.title.as_str(),
                );
                if !item.detail.is_empty() {
                    row_line = row_line
                        .push(Tone::Faint, " · ")
                        .push(item.tone, item.detail.as_str());
                }
                Element::Pick {
                    part: to.part(&item.id),
                    label: item.title.clone(),
                    selected: item.selected,
                    content: Box::new(Element::Text {
                        role: TypeRole::Body,
                        lines: vec![row_line],
                        wrap: true,
                    }),
                }
            })
            .collect();
        Element::column(Space::Xs, children)
    }
}

/// Single-line interactive input field with an explicit stable `PartId` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedField {
    pub id: String,
    pub label: String,
    pub value: String,
    pub hint: String,
}

impl NamedField {
    /// Creates a named single-line input field.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            value: value.into(),
            hint: hint.into(),
        }
    }
}

impl Piece for NamedField {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let shown = if self.value.is_empty() {
            Line::new().push(Tone::Muted, to.text(&self.hint).into_owned())
        } else {
            Line::new().push(Tone::Plain, to.text(&self.value).into_owned())
        };
        vec![to.cut(
            &Line::new()
                .plain("  ")
                .push(Tone::Strong, format!("{}: ", to.text(&self.label)))
                .then(shown),
        )]
    }

    fn markup(&self, _to: &Markup) -> String {
        let shown = if self.value.is_empty() {
            &self.hint
        } else {
            &self.value
        };
        format!(
            "**{}**: {}",
            markup::plain_text(&self.label),
            markup::plain_text(shown)
        )
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let end = self.value.len();
        Element::Field {
            part: to.part(&self.id),
            label: self.label.clone(),
            value: self.value.clone(),
            selection: Selection::collapsed(end),
            hint: self.hint.clone(),
            multiline: false,
        }
    }
}

/// Multi-line interactive text editor with an explicit stable `PartId` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedTextArea {
    pub id: String,
    pub label: String,
    pub value: String,
    pub hint: String,
    pub rows: usize,
}

impl NamedTextArea {
    /// Creates a named multi-line text area.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
        hint: impl Into<String>,
        rows: usize,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            value: value.into(),
            hint: hint.into(),
            rows: rows.max(2),
        }
    }
}

impl Piece for NamedTextArea {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        TextArea::new(self.label.as_str())
            .value(self.value.as_str())
            .hint(self.hint.as_str())
            .rows(self.rows)
            .focused(false)
            .cells(to)
    }

    fn markup(&self, to: &Markup) -> String {
        TextArea::new(self.label.as_str())
            .value(self.value.as_str())
            .hint(self.hint.as_str())
            .rows(self.rows)
            .focused(false)
            .markup(to)
    }

    fn boxes(&self, to: &Boxes) -> Element {
        let end = self.value.len();
        Element::Field {
            part: to.part(&self.id),
            label: self.label.clone(),
            value: self.value.clone(),
            selection: Selection::collapsed(end),
            hint: self.hint.clone(),
            multiline: true,
        }
    }
}

/// Closed-list dropdown selector with an explicit stable `PartId` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSelect {
    pub id: String,
    pub label: String,
    pub selected: String,
    pub options: Vec<(String, String)>,
}

impl NamedSelect {
    /// Creates a named closed-list select control.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        selected: impl Into<String>,
        options: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            selected: selected.into(),
            options: options
                .into_iter()
                .map(|(v, l)| (v.into(), l.into()))
                .collect(),
        }
    }
}

impl Piece for NamedSelect {
    fn cells(&self, to: &Cells) -> Vec<Line> {
        let chosen = self
            .options
            .iter()
            .find(|(v, _)| v == &self.selected)
            .map_or(self.selected.as_str(), |(_, l)| l.as_str());
        vec![to.cut(
            &Line::new()
                .plain("  ")
                .push(Tone::Strong, format!("{}: ", to.text(&self.label)))
                .push(Tone::Plain, to.text(chosen).into_owned()),
        )]
    }

    fn markup(&self, _to: &Markup) -> String {
        let chosen = self
            .options
            .iter()
            .find(|(v, _)| v == &self.selected)
            .map_or(self.selected.as_str(), |(_, l)| l.as_str());
        format!(
            "**{}**: {}",
            markup::plain_text(&self.label),
            markup::plain_text(chosen)
        )
    }

    fn boxes(&self, to: &Boxes) -> Element {
        Element::Select {
            part: to.part(&self.id),
            label: self.label.clone(),
            selected: self.selected.clone(),
            options: self
                .options
                .iter()
                .map(|(value, label)| SelectOption {
                    value: value.clone(),
                    label: label.clone(),
                })
                .collect(),
        }
    }
}
