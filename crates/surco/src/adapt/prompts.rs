//! Prompt, decision, form, diffstat, and notice adapters into [`surco_core`].

use surco_core::components as sc;

use super::doc_to_surco_terminal;
use crate::components::{
    Card, CardBody, Chosen, Decision, DecisionOption, Desk, DeskFoot, Diffstat, FileRow,
    FindingList, FindingRow, FootRow, Form, FormFoot, FormRow, FormValue, MoreFiles, Next, Pane,
    Place, Problem, RailGroup, RailRow, Refusal, RoundRow, RoundStanding, Severity,
};
use crate::look::Look;

pub(crate) fn card_to_surco(c: &Card) -> sc::Card {
    let body = match &c.body {
        CardBody::Choosing { choices, then } => sc::CardBody::Choosing {
            choices: choices.clone(),
            then: then.clone(),
        },
        CardBody::Saying {
            choices,
            asks,
            typed,
            refused,
        } => sc::CardBody::Saying {
            choices: choices.clone(),
            asks: asks.clone(),
            typed: typed.clone(),
            refused: refused.clone(),
        },
        CardBody::Round(rows) => sc::CardBody::Round(rows.iter().map(round_row_to_surco).collect()),
    };
    sc::Card {
        question: c.question.clone(),
        edge: c.edge.clone(),
        about: c.about.clone(),
        blocks: Vec::new(),
        badge: None,
        body,
        legend: c.legend.clone(),
    }
}

fn round_row_to_surco(row: &RoundRow) -> sc::RoundRow {
    let state = match &row.stands {
        RoundStanding::Answered(a) => sc::RoundState::Answered(a.clone()),
        RoundStanding::Typing { typed, refused } => sc::RoundState::Typing {
            typed: typed.clone(),
            refused: refused.clone(),
        },
        RoundStanding::Picking {
            choices,
            filter,
            refused,
        } => sc::RoundState::Picking {
            choices: choices.clone(),
            filter: filter.clone(),
            refused: refused.clone(),
        },
        RoundStanding::Ahead => sc::RoundState::Ahead,
    };
    sc::RoundRow {
        asked: row.asked.clone(),
        note: row.note.clone(),
        status: None,
        state,
    }
}

/// Converts a Yunta [`Desk`] into a [`surco_core::components::Desk`] for terminal layout,
/// sizing `pane.doc` at [`Desk::pane_cells`] and adapting nested prompts for terminal width.
pub(crate) fn desk_to_surco_terminal(d: &Desk, look: &Look) -> sc::Desk {
    sc::Desk {
        title: d.title.clone(),
        edge: d.edge.clone(),
        gist: d.gist.clone(),
        asked: d.asked.clone(),
        rail: d.rail.iter().map(rail_group_to_surco).collect(),
        pane: pane_to_surco_terminal(&d.pane, look),
        foot: desk_foot_to_surco(&d.foot),
    }
}

fn rail_group_to_surco(g: &RailGroup) -> sc::RailGroup {
    let rows = g
        .rows
        .iter()
        .map(|row| match row {
            RailRow::Stop {
                lead,
                name,
                pointed,
            } => sc::RailRow::Stop {
                lead: lead.clone(),
                name: name.clone(),
                pointed: *pointed,
            },
            RailRow::Tally { what, count, key } => sc::RailRow::Tally {
                what: what.clone(),
                count: *count,
                key: *key,
            },
            RailRow::Weighs(w) => sc::RailRow::Weighs(w.clone()),
        })
        .collect();
    sc::RailGroup {
        title: g.title.clone(),
        rows,
    }
}

fn pane_to_surco_terminal(p: &Pane, look: &Look) -> sc::Pane {
    let pane_look = Look {
        width: crate::look::Width::row(crate::components::Desk::pane_cells(look), None),
        ..*look
    };
    sc::Pane {
        title: p.title.clone(),
        edge: p.edge.clone(),
        place: p.place.clone(),
        doc: doc_to_surco_terminal(&p.doc, &pane_look),
        sight: p.sight,
    }
}

fn desk_foot_to_surco(f: &DeskFoot) -> sc::DeskFoot {
    let row = match &f.row {
        FootRow::Options { named, more } => sc::FootRow::Options {
            named: named.clone(),
            more: *more,
        },
        FootRow::Confirming(c) => sc::FootRow::Confirming(c.clone()),
        FootRow::Saying {
            chosen,
            asks,
            typed,
            refused,
        } => sc::FootRow::Saying {
            chosen: chosen.clone(),
            asks: asks.clone(),
            typed: typed.clone(),
            refused: refused.clone(),
        },
    };
    sc::DeskFoot {
        question: f.question.clone(),
        row,
        legend: f.legend.clone(),
    }
}

pub(crate) fn diffstat_to_surco(d: &Diffstat) -> sc::Diffstat {
    sc::Diffstat {
        files: d.files.iter().map(file_row_to_surco).collect(),
        more: d.more.as_ref().map(more_files_to_surco),
    }
}

fn file_row_to_surco(f: &FileRow) -> sc::FileRow {
    sc::FileRow {
        path: f.path.clone(),
        added: f.added,
        removed: f.removed,
        note: None,
    }
}

fn more_files_to_surco(m: &MoreFiles) -> sc::MoreFiles {
    sc::MoreFiles {
        files: m.files,
        added: m.added,
        removed: m.removed,
    }
}

pub(crate) fn decision_to_surco(d: &Decision) -> sc::Decision {
    let chosen = match &d.chosen {
        Chosen::Here { commands } => sc::Chosen::Here {
            commands: commands.clone(),
        },
        Chosen::OnTheForge { forge, elsewhere } => sc::Chosen::OnTheForge {
            forge: forge.clone(),
            elsewhere: elsewhere.clone(),
        },
    };
    sc::Decision {
        chosen,
        options: d.options.iter().map(decision_option_to_surco).collect(),
        otherwise: d
            .otherwise
            .iter()
            .map(|(cmd, does)| (cmd.clone(), (*does).to_string()))
            .collect(),
    }
}

fn decision_option_to_surco(o: &DecisionOption) -> sc::DecisionOption {
    sc::DecisionOption {
        id: o.id.clone(),
        label: o.label.clone(),
        tradeoff: o.tradeoff.clone(),
        asks: o.asks.clone(),
    }
}

/// Converts a Yunta [`Form`] for terminal rendering, pre-rendering `foot.strokes` as
/// terminal furrow `Line`s in `said[0]`. Must only be called by terminal surfaces.
pub(crate) fn form_to_surco_terminal(f: &Form, look: &Look) -> sc::Form {
    sc::Form {
        asked: f.asked.clone(),
        hint: f.hint.clone(),
        rows: f.rows.iter().map(form_row_to_surco).collect(),
        focus: f.focus,
        foot: f
            .foot
            .as_ref()
            .map(|foot| form_foot_to_surco_terminal(foot, look)),
    }
}

fn form_row_to_surco(r: &FormRow) -> sc::FormRow {
    let value = match &r.value {
        FormValue::Typed { typed, placeholder } => sc::FormValue::Typed {
            typed: typed.clone(),
            placeholder: placeholder.clone(),
        },
        FormValue::Listed(c) => sc::FormValue::Listed(c.clone()),
        FormValue::Words(w) => sc::FormValue::Words(w.clone()),
    };
    sc::FormRow {
        label: r.label.clone(),
        value,
        description: r.description.clone(),
        refusal: r.refusal.clone(),
    }
}

fn form_foot_to_surco_terminal(f: &FormFoot, look: &Look) -> sc::FormFoot {
    let inside = look
        .width
        .cells()
        .saturating_sub(crate::width::cell_width(crate::width::INDENT));
    let mut said =
        Vec::with_capacity(f.said.len() + usize::from(!f.strokes.is_empty() && inside > 0));
    if !f.strokes.is_empty() && inside > 0 {
        let standings: Vec<_> = f.strokes.iter().map(|s| s.standing).collect();
        said.push(crate::surface::Terminal::on(*look).furrow(&standings, inside));
    }
    said.extend(f.said.iter().cloned());
    sc::FormFoot {
        heading: f.heading.clone(),
        strokes: Vec::new(),
        said,
    }
}

pub(crate) fn finding_list_to_surco(f: &FindingList) -> sc::FindingList {
    sc::FindingList {
        rows: f.rows.iter().map(finding_row_to_surco).collect(),
        pointed: f.pointed,
        more: None,
    }
}

fn finding_row_to_surco(r: &FindingRow) -> sc::FindingRow {
    sc::FindingRow {
        severity_mark: r.severity_mark,
        severity: r.severity.clone(),
        title: r.title.clone(),
        answer: r.answer.clone(),
        note: None,
    }
}

pub(crate) fn problem_to_surco(p: &Problem) -> sc::Problem {
    let severity = match p.severity {
        Severity::Error => sc::Severity::Error,
        Severity::Warning => sc::Severity::Warning,
    };
    sc::Problem {
        severity,
        code: None,
        said: p.said.clone(),
        at: p.at.as_ref().map(place_to_surco),
        so: None,
        fix: None,
        help: p.help.clone(),
    }
}

fn place_to_surco(p: &Place) -> sc::Place {
    sc::Place {
        path: p.path.clone(),
        line: p.line,
        col: p.col,
        source: p.source.clone(),
        len: p.len,
        marked: p.marked,
        note: None,
        wash: false,
    }
}

pub(crate) fn refusal_to_surco(r: &Refusal) -> sc::Refusal {
    sc::Refusal {
        said: r.said.clone(),
        detail: r.detail.clone(),
    }
}

pub(crate) fn next_to_surco(n: &Next) -> sc::Next {
    sc::Next {
        steps: n
            .steps
            .iter()
            .map(|(cmd, gloss)| (cmd.clone(), (*gloss).to_string()))
            .collect(),
    }
}
