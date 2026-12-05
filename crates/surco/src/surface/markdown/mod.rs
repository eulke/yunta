//! A document as Markdown: delegates standard leaf blocks to [`surco_markdown`]
//! while keeping domain blocks (`Furrow`, `Ribbon`, `Runs`, `AtAGlance`, `Nodes`),
//! `Desk`, and Yunta's Markdown edge rules intact.

use crate::components::{Edge, Lead, Marked, Runs, Section};
use crate::doc::{Block, Doc};
use crate::glyphs::{Glyphs, Mark};
use crate::look::{Look, Width};
use crate::motion::Motion;
use crate::paint::Paint;
use crate::surface::Surface;
use text::{cell, cell_code_span, code_span, line, plain_text, rows};

mod asked;
mod description;
mod desk;
pub(in crate::surface) mod fold;
mod headline;
mod screen;
mod text;

pub use description::{Description, Leaves};

/// How one page is written: as a file or as a forge's description, what it
/// leaves out, and whether the block at hand stands inside a fold.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Page {
    /// A forge's description, under the title the forge draws: its first
    /// headline is a line, and a document's title a heading of the second
    /// level.
    description: bool,
    /// What the page leaves out of its blocks.
    leaves: Leaves,
    /// Whether the block stands inside a fold, where an alert cannot.
    folded: bool,
}

/// A Markdown file or a forge's page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Markdown;

/// The set a Markdown reader is drawn with: any viewer draws it.
const GLYPHS: Glyphs = Glyphs::Unicode;

impl Markdown {
    /// The look a document is built with for a Markdown reader: its glyphs,
    /// no paint, no width, since a viewer wraps a file's words, and nothing
    /// that turns, since a file is read rather than watched.
    pub fn look(&self) -> Look {
        Look {
            glyphs: GLYPHS,
            paint: Paint::Plain,
            width: Width::of(None, None),
            motion: Motion::Still,
        }
    }
}

impl Surface for Markdown {
    /// The document, its blocks separated by a blank line.
    type Output = String;

    fn draw(&self, doc: &Doc) -> String {
        drawn(doc, Page::default())
    }
}

/// `doc` written as `page` says, its blocks separated by a blank line.
fn drawn(doc: &Doc, page: Page) -> String {
    let blocks: Vec<String> = doc
        .blocks()
        .iter()
        .enumerate()
        .map(|(at, drawn)| match (at, drawn) {
            // A document's first headline is its title.
            (0, Block::Headline(headline)) => headline::first(headline, page),
            // The furrow is a picture of what the facts below say in words.
            (_, Block::Furrow(_)) => String::new(),
            _ => block(drawn, 0, page),
        })
        .filter(|drawn| !drawn.trim().is_empty())
        .collect();
    match blocks.is_empty() {
        true => String::new(),
        false => format!("{}\n", blocks.join("\n\n")),
    }
}

/// One block at `depth` sections deep, written as `page` says.
fn block(drawn: &Block, depth: usize, page: Page) -> String {
    match drawn {
        Block::Headline(headline) => headline::headline(headline),
        Block::Ribbon(ribbon) => screen::ribbon(ribbon),
        Block::Runs(runs) => self::runs(runs),
        Block::AtAGlance(glance) => screen::at_a_glance(glance),
        Block::TypedAnswer(asked) => asked::typed_answer(asked),
        Block::WordChoice(choice) => screen::word_choice(choice),
        Block::Form(form) => asked::form(form),
        Block::Survey(survey) => asked::survey(survey, depth, page),
        Block::Desk(desk) => desk::desk(desk, page),
        Block::SameAtAShell(same) => screen::same_at_a_shell(same),
        Block::Legend(legend) => screen::legend(legend),
        Block::KeyList(list) => screen::key_list(list),
        Block::Attention(attention) => screen::attention(attention),
        Block::Noted(noted) => screen::noted(noted),
        Block::Heading(title) => format!("{} {}", "#".repeat(2 + depth), plain_text(title)),
        Block::Title(title) => headline::title(title, page),
        Block::Section(section) => self::section(section, depth, page),
        Block::Fold(fold) => fold::fold(&fold.0, depth, page),
        Block::Note(note) => format!("_{}_", plain_text(&note.0)),
        Block::Marked(marked) => self::marked(marked, page),
        Block::Furrow(_) | Block::Wordmark(_) | Block::Horizon(_) => String::new(),
        _ => via_surco(drawn, page),
    }
}

/// Adapts a standard leaf block to `surco_core` and renders it with `surco_markdown`.
fn via_surco(drawn: &Block, page: Page) -> String {
    use surco_markdown::Surface as _;
    let Some(sc_block) = crate::adapt::block_to_surco_markdown(drawn) else {
        return String::new();
    };
    let doc = surco_core::Doc::new().with(sc_block);
    let rendered = match page.leaves {
        Leaves::Nothing => surco_markdown::Markdown::new().draw(&doc),
        leaves => surco_markdown::Description::new(leaves).draw(&doc),
    };
    rendered.strip_suffix('\n').unwrap_or(&rendered).to_string()
}

/// A section's leading mark, ordinal, or pointer, followed by the space that
/// separates it from the title.
fn lead(section: &Section) -> String {
    match section.lead {
        Some(Lead::Mark(mark)) => format!("{} ", GLYPHS.mark(mark)),
        Some(Lead::Ordinal(at)) => format!("{at}  "),
        Some(Lead::Pointer { on: true }) => format!("{} ", GLYPHS.pointer()),
        Some(Lead::Pointer { on: false }) | None => String::new(),
    }
}

/// A section: its title as a heading a level under the document's, and
/// each of its blocks a level deeper.
fn section(section: &Section, depth: usize, page: Page) -> String {
    let mut parts = vec![format!(
        "{} {}{}",
        "#".repeat(2 + depth),
        lead(section),
        plain_text(section.title.text().trim())
    )];
    parts.extend(
        section
            .blocks
            .iter()
            .map(|inner| block(inner, depth + 1, page))
            .filter(|drawn| !drawn.trim().is_empty()),
    );
    parts.join("\n\n")
}

/// A list of items that each carry the same mark. A caution outside a fold
/// is an alert; anywhere else, each item is a list item with its mark beside
/// it, and each further line of an item kept under the item's first line.
fn marked(marked: &Marked, page: Page) -> String {
    match (marked.mark, page.folded) {
        (Mark::Caution, false) if !marked.items.is_empty() => alert(marked),
        _ => {
            let first = format!("- {} ", GLYPHS.mark(marked.mark));
            marked
                .items
                .iter()
                .map(|item| text::item(&first, "  ", &plain_text(item)))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

/// A caution as an alert: its tag on a line of its own, then each item as a
/// list item within the quote, each further line of it kept inside the quote.
fn alert(marked: &Marked) -> String {
    std::iter::once("> [!CAUTION]".to_string())
        .chain(
            marked
                .items
                .iter()
                .map(|item| text::item("> - ", ">   ", &plain_text(item))),
        )
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each run as a table row: where it stands, and whether it is pointed at or picked;
/// its handle, what it runs, what holds it, and its edge.
fn held(row: &crate::components::RunLine) -> String {
    match row.pointed {
        true => format!("{} ", GLYPHS.pointer()),
        false => String::new(),
    }
}

/// Each run as a table row: where it stands, and whether it is pointed at or picked;
/// its handle, what it runs, what holds it, and its edge.
fn runs(runs: &Runs) -> String {
    let mut out = String::from("| | run | workflow | where it stands | |\n|---|---|---|---|---|");
    for row in &runs.rows {
        let edge = match &row.edge {
            Edge::Age(age) => cell(age),
            Edge::Command(command) => cell_code_span(command),
        };
        out.push_str(&format!(
            "\n| {}{} {}{} | {} | {} | {} | {edge} |",
            held(row),
            GLYPHS.mark(row.standing.mark()),
            row.standing.word(),
            match row.marked {
                true => ", picked",
                false => "",
            },
            cell_code_span(&row.handle),
            cell(&row.name()),
            cell(&row.said),
        ));
    }
    out
}
