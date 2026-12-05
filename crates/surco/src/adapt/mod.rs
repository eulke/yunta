//! Adapters converting Yunta's domain and compatibility components into
//! [`surco_core`] types for delegation to `surco-cli` (`_terminal`) and
//! `surco-markdown` (`_markdown`).

mod prompts;

pub(crate) use prompts::{
    card_to_surco, decision_to_surco, desk_to_surco_terminal, diffstat_to_surco,
    finding_list_to_surco, form_to_surco_terminal, next_to_surco, problem_to_surco,
    refusal_to_surco,
};

use surco_core::components as sc;

use crate::components::{
    Answer, Attention, Code, Column, Headline, Holds, Overlay, Region, Row, Table,
};
use crate::doc::{Block, Doc};
use crate::glyphs::{Glyphs, YUNTA_WORDMARK};
use crate::look::Look;
use crate::surface::terminal::runs::LinedUp;

pub(crate) fn wordmark_to_surco() -> sc::Wordmark {
    sc::Wordmark::centered(YUNTA_WORDMARK, "yunta")
}

/// Converts a Yunta [`Doc`] for terminal rendering via `surco-cli`.
pub(crate) fn doc_to_surco_terminal(doc: &Doc, look: &Look) -> surco_core::Doc {
    let mut out = surco_core::Doc::new();
    for block in doc.blocks() {
        out.push(block_to_surco_terminal(block, look));
    }
    out
}

/// Converts a pure leaf [`Block`] for non-terminal Markdown rendering, returning `None`
/// for container and Yunta domain blocks handled natively by `surface::markdown`.
pub(crate) fn block_to_surco_markdown(block: &Block) -> Option<surco_core::Block> {
    if let Some(converted) = shared_leaf_to_surco(block) {
        return Some(converted);
    }
    match block {
        Block::Nodes(nodes) => Some(surco_core::Block::Table(table_to_surco(
            &nodes.table(Glyphs::Unicode),
        ))),
        _ => None,
    }
}

/// Converts a [`Block`] for terminal rendering via `surco-cli`, including terminal-only
/// `Form` furrow injection and terminal-width `Desk` / `Section` sizing.
pub(crate) fn block_to_surco_terminal(block: &Block, look: &Look) -> surco_core::Block {
    if let Block::Table(table) = block {
        if crate::surface::terminal::table::needs_full_header(table, look) {
            return surco_core::Block::Lines(crate::surface::terminal::table::lines(
                table, look, true,
            ));
        }
    }
    if let Some(converted) = shared_leaf_to_surco(block) {
        return converted;
    }
    match block {
        Block::Form(f) => surco_core::Block::Form(form_to_surco_terminal(f, look)),
        Block::Furrow(furrow) => surco_core::Block::Lines(furrow.lines(look)),
        Block::Ribbon(ribbon) => surco_core::Block::Lines(ribbon.lines(look)),
        Block::Nodes(nodes) => {
            let table = nodes.table(look.glyphs);
            if crate::surface::terminal::table::needs_full_header(&table, look) {
                surco_core::Block::Lines(crate::surface::terminal::table::lines(
                    &table, look, false,
                ))
            } else {
                surco_core::Block::Table(table_to_surco_terminal(&table))
            }
        }
        Block::Runs(runs) => {
            surco_core::Block::Lines(runs.lines(look, LinedUp::among(std::slice::from_ref(block))))
        }
        Block::AtAGlance(glance) => surco_core::Block::Lines(glance.lines(look)),
        Block::Wordmark(_) => surco_core::Block::Wordmark(wordmark_to_surco()),
        Block::Section(section) => {
            surco_core::Block::Section(section_to_surco_terminal(section, look))
        }
        Block::Fold(fold) => {
            surco_core::Block::Fold(sc::Fold(section_to_surco_terminal(&fold.0, look)))
        }
        Block::Desk(desk) => surco_core::Block::Desk(Box::new(desk_to_surco_terminal(desk, look))),
        _ => surco_core::Block::Lines(Vec::new()),
    }
}

fn shared_leaf_to_surco(block: &Block) -> Option<surco_core::Block> {
    if let Some(converted) = shared_content_leaf(block) {
        return Some(converted);
    }
    Some(match block {
        Block::Title(t) => surco_core::Block::Title(t.clone()),
        Block::Heading(h) => surco_core::Block::Heading(h.clone()),
        Block::Prose(p) => surco_core::Block::Prose(p.clone()),
        Block::Note(n) => surco_core::Block::Note(n.clone()),
        Block::Markdown(m) => surco_core::Block::Markdown(m.clone()),
        Block::Marked(m) => surco_core::Block::Marked(m.clone()),
        Block::Concern(c) => surco_core::Block::Concern(c.clone()),
        Block::Diagram(d) => surco_core::Block::Diagram(d.clone()),
        Block::Code(c) => surco_core::Block::Code(code_to_surco(c)),
        Block::Lines(l) => surco_core::Block::Lines(l.clone()),
        Block::Rows(r) => surco_core::Block::Rows(r.clone()),
        Block::Feed(f) => surco_core::Block::Feed(f.clone()),
        Block::Meter(m) => surco_core::Block::Meter(m.clone()),
        Block::Horizon(h) => surco_core::Block::Horizon(*h),
        Block::Form(_)
        | Block::Furrow(_)
        | Block::Ribbon(_)
        | Block::Nodes(_)
        | Block::Runs(_)
        | Block::AtAGlance(_)
        | Block::Wordmark(_)
        | Block::Section(_)
        | Block::Fold(_)
        | Block::Desk(_) => return None,
        _ => return None,
    })
}

fn shared_content_leaf(block: &Block) -> Option<surco_core::Block> {
    Some(match block {
        Block::Headline(h) => surco_core::Block::Headline(headline_to_surco(h)),
        Block::Gist(g) => surco_core::Block::Gist(g.clone()),
        Block::Fields(f) => surco_core::Block::Fields(f.clone()),
        Block::Labelled(l) => surco_core::Block::Labelled(l.clone()),
        Block::Table(t) => surco_core::Block::Table(table_to_surco(t)),
        Block::Evidence(e) => surco_core::Block::Evidence(e.clone()),
        Block::Said(s) => surco_core::Block::Said(s.clone()),
        Block::Paths(p) => surco_core::Block::Paths(p.clone()),
        Block::Diffstat(d) => surco_core::Block::Diffstat(diffstat_to_surco(d)),
        Block::Decision(d) => surco_core::Block::Decision(decision_to_surco(d)),
        Block::Card(c) => surco_core::Block::Card(card_to_surco(c)),
        Block::TypedAnswer(t) => surco_core::Block::TypedAnswer(t.clone()),
        Block::ChoiceList(c) => surco_core::Block::ChoiceList(c.clone()),
        Block::WordChoice(w) => surco_core::Block::WordChoice(w.clone()),
        Block::Survey(s) => surco_core::Block::Survey(s.clone()),
        Block::Checklist(c) => surco_core::Block::Checklist(c.clone()),
        Block::Findings(f) => surco_core::Block::Findings(finding_list_to_surco(f)),
        Block::Problem(p) => surco_core::Block::Problem(problem_to_surco(p)),
        Block::Refusal(r) => surco_core::Block::Refusal(refusal_to_surco(r)),
        Block::Next(n) => surco_core::Block::Next(next_to_surco(n)),
        Block::SameAtAShell(s) => surco_core::Block::SameAtAShell(s.clone()),
        Block::Legend(l) => surco_core::Block::Legend(l.clone()),
        Block::KeyList(k) => surco_core::Block::KeyList(k.clone()),
        Block::Attention(a) => surco_core::Block::Attention(attention_to_surco(a)),
        Block::Noted(n) => surco_core::Block::Noted(n.clone()),
        _ => return None,
    })
}

fn section_to_surco_terminal(section: &crate::components::Section, look: &Look) -> sc::Section {
    let inner = crate::surface::terminal::Terminal::on(*look)
        .one_step_under()
        .look;
    sc::Section {
        lead: section.lead,
        title: section.title.clone(),
        blocks: section
            .blocks
            .iter()
            .map(|b| block_to_surco_terminal(b, &inner))
            .collect(),
    }
}

pub(crate) fn headline_to_surco(h: &Headline) -> sc::Headline {
    sc::Headline {
        mark: h.mark,
        subject: h.subject.clone(),
        said: h.said.clone(),
        facts: h.facts.clone(),
        fact_tones: Vec::new(),
        edge: h.edge.clone(),
        edge_said_elsewhere: h.edge_said_elsewhere,
    }
}

pub(crate) fn attention_to_surco(a: &Attention) -> sc::Attention {
    let answer = match &a.answer {
        Answer::Command(c) => sc::Answer::Command(c.clone()),
        Answer::Key(b) => sc::Answer::Key(b.clone()),
        Answer::Elsewhere => sc::Answer::Elsewhere,
        Answer::Unkeyed => sc::Answer::Unkeyed,
    };
    sc::Attention {
        subject: a.subject.clone(),
        asks: a.asks.clone(),
        answer,
        status: None,
    }
}

pub(crate) fn table_to_surco(t: &Table) -> sc::Table {
    table_with_ids(t, true)
}

pub(crate) fn table_to_surco_terminal(t: &Table) -> sc::Table {
    table_with_ids(t, false)
}

fn table_with_ids(t: &Table, keep_ids: bool) -> sc::Table {
    sc::Table {
        columns: t.columns.iter().map(column_to_surco).collect(),
        rows: t.rows.iter().map(|r| row_to_surco(r, keep_ids)).collect(),
    }
}

fn column_to_surco(c: &Column) -> sc::Column {
    let holds = match c.holds {
        Holds::State => sc::Holds::State,
        Holds::Id => sc::Holds::Id,
        Holds::Words => sc::Holds::Words,
        Holds::Figure => sc::Holds::Figure,
        Holds::Rest => sc::Holds::Rest,
        Holds::Prose => sc::Holds::Prose,
    };
    sc::Column {
        title: c.title.to_string(),
        holds,
        min_width: (c.holds == Holds::State).then_some(crate::words::Standing::WIDEST),
    }
}

fn row_to_surco(r: &Row, keep_ids: bool) -> sc::Row {
    sc::Row {
        mark: r.mark,
        cells: r
            .cells
            .iter()
            .map(|c| sc::Cell {
                text: c.text.clone(),
                tone: c.tone,
                id: if keep_ids { c.id.clone() } else { None },
            })
            .collect(),
    }
}

pub(crate) fn code_to_surco(c: &Code) -> sc::Code {
    sc::Code {
        at: c.at.clone(),
        within: c.within.clone(),
        what: c.what.clone(),
        lines: c.lines.clone(),
        whole: c.whole,
        rest: c.rest.clone(),
        against: c.against.clone(),
        start_line: None,
    }
}

/// Widest terminal column width when laying out a `CardBody::Round` prompt in a pane.
const ROUND_MOST: usize = 110;

/// Width of one vertical box border upright in cells.
const BOX_UPRIGHT: usize = 1;

pub(crate) fn region_to_surco(r: &Region, look: &Look, has_instead: bool) -> sc::Region {
    let is_scrolled =
        !r.lists_runs && is_scrolled_blocks(r.doc.blocks()) && uses_yunta_rhythm(r.doc.blocks());
    let doc_look = region_doc_look(r, look, has_instead);
    let doc = if is_scrolled {
        let lines = crate::surface::terminal::Terminal::on(doc_look).lines(&r.doc);
        surco_core::Doc::new().with(surco_core::Block::Rows(lines))
    } else {
        doc_to_surco_terminal(&r.doc, &doc_look)
    };
    let abridged = r
        .abridged
        .iter()
        .map(|blocks| {
            if is_scrolled {
                let lines = crate::surface::terminal::Terminal::on(doc_look).in_rhythm(blocks);
                vec![surco_core::Block::Rows(lines)]
            } else {
                blocks
                    .iter()
                    .map(|b| block_to_surco_terminal(b, &doc_look))
                    .collect()
            }
        })
        .collect();
    sc::Region {
        title: r.title.clone(),
        edge: r.edge.clone(),
        doc,
        abridged,
        sight: r.sight,
        measure: r.measure,
        lists_items: r.lists_runs,
    }
}

fn card_look(doc: &Doc, look: &Look) -> Option<Look> {
    let at = doc.prompt_at()?;
    let Block::Card(card) = &doc.blocks()[at] else {
        return None;
    };
    Some(match card.body {
        crate::components::CardBody::Round(_) => Look {
            width: look.width.within(ROUND_MOST),
            ..*look
        },
        _ => *look,
    })
}

fn region_doc_look(r: &Region, look: &Look, has_instead: bool) -> Look {
    if has_instead && r.title.is_empty() && matches!(r.doc.blocks(), [Block::Form(_)]) {
        return *look;
    }
    if let Some(card) = card_look(&r.doc, look) {
        return card;
    }
    let pane = look.width.cells();
    match r.measure.filter(|m| m.cells < pane) {
        Some(m) => Look {
            width: crate::look::Width::exact(m.cells).in_a_pane(pane),
            ..*look
        },
        None => *look,
    }
}

fn is_scrolled_blocks(blocks: &[Block]) -> bool {
    !blocks.iter().any(|b| match b {
        Block::Card(_)
        | Block::Desk(_)
        | Block::TypedAnswer(_)
        | Block::ChoiceList(_)
        | Block::WordChoice(_)
        | Block::Form(_)
        | Block::Survey(_)
        | Block::Feed(_)
        | Block::Horizon(_)
        | Block::KeyList(_) => true,
        Block::Section(s) | Block::Fold(crate::components::Fold(s)) => {
            !is_scrolled_blocks(&s.blocks)
        }
        _ => false,
    })
}

fn uses_yunta_rhythm(blocks: &[Block]) -> bool {
    blocks.iter().any(|b| match b {
        Block::Furrow(_)
        | Block::Ribbon(_)
        | Block::AtAGlance(_)
        | Block::Nodes(_)
        | Block::Runs(_) => true,
        Block::Section(s) | Block::Fold(crate::components::Fold(s)) => uses_yunta_rhythm(&s.blocks),
        _ => false,
    })
}

pub(crate) fn overlay_to_surco(o: &Overlay, look: &Look, cells: usize) -> sc::Overlay {
    let inset = usize::from(o.doc.prompt_at().is_none());
    let short_of_the_far = usize::from(o.confirms);
    let room = cells.saturating_sub(2 * BOX_UPRIGHT + inset + short_of_the_far);
    let inside = Look {
        width: crate::look::Width::exact(room).lending(short_of_the_far),
        ..*look
    };
    let doc_look = card_look(&o.doc, &inside).unwrap_or(inside);
    sc::Overlay {
        title: o.title.clone(),
        doc: doc_to_surco_terminal(&o.doc, &doc_look),
        legend: o.legend.clone(),
        sight: o.sight,
        confirms: o.confirms,
    }
}

/// Converts [`Survey::blocks`](sc::Survey::blocks) output back into Yunta [`Block`]s for HTML rendering.
pub(crate) fn survey_blocks(survey: &sc::Survey, glyphs: Glyphs) -> Vec<Block> {
    survey
        .blocks(glyphs)
        .into_iter()
        .filter_map(|b| match b {
            surco_core::Block::Lines(l) => Some(Block::Lines(l)),
            surco_core::Block::Heading(h) => Some(Block::Heading(h)),
            surco_core::Block::Rows(r) => Some(Block::Rows(r)),
            _ => None,
        })
        .collect()
}
