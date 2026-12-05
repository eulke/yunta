//! Every text a Yunta screen holds, in ASCII: delegates to
//! [`surco_core::glyphs::InAscii`] for shared primitives and components while
//! converting Yunta's domain and adapter blocks.

use super::*;
use crate::doc::Block;
use crate::glyphs::InAscii;
use crate::words::Standing;

/// Each of these as it was: none holds a text.
macro_rules! as_it_was {
    ($($kind:ty),* $(,)?) => {
        $(impl InAscii for $kind {
            fn in_ascii(&self) -> Self {
                *self
            }
        })*
    };
}

as_it_was!(Standing, Branch, Holds, Severity);

/// Each of these taken apart field by field and put back with each field in ASCII.
macro_rules! field_by_field {
    ($($kind:ident { $($field:ident),* $(,)? }),* $(,)?) => {
        $(impl InAscii for $kind {
            fn in_ascii(&self) -> Self {
                let $kind { $($field),* } = self;
                $kind { $($field: $field.in_ascii()),* }
            }
        })*
    };
}

field_by_field! {
    AtAGlance { facts, acts },
    Attention { subject, asks, answer },
    Card { question, edge, about, body, legend },
    Code { at, within, what, lines, whole, rest, against },
    Column { title, holds },
    Count { standing, runs },
    Decision { chosen, options, otherwise },
    DecisionOption { id, label, tradeoff, asks },
    Desk { title, edge, gist, asked, rail, pane, foot },
    DeskFoot { question, row, legend },
    Diffstat { files, more },
    FileRow { path, added, removed },
    FindingList { rows, pointed },
    FindingRow { severity_mark, severity, title, answer },
    Form { asked, hint, rows, focus, foot },
    FormFoot { heading, strokes, said },
    FormRow { label, value, description, refusal },
    Headline { mark, subject, said, facts, edge, edge_said_elsewhere },
    MoreFiles { files, added, removed },
    Next { steps },
    NodeRow { mark, word, id, branch, returns, note, took, took_by_person, spent },
    NodeTable { rows },
    Overlay { title, doc, legend, sight, confirms },
    Pane { title, edge, place, doc, sight },
    Problem { severity, said, at, help },
    RailGroup { title, rows },
    Refusal { said, detail },
    Region { title, edge, doc, abridged, sight, measure, lists_runs },
    Ribbon { stretches, events },
    RoundRow { asked, note, stands },
    Row { mark, cells },
    RunLine { standing, handle, workflow, mode, furrow, said, edge, pointed, marked },
    Runs { rows },
    Section { lead, title, blocks },
    Side { region, at, focused, instead },
    Stretch { name, standing },
    Table { columns, rows },
}

/// Each of these, a struct of one field, put back with that field in ASCII.
macro_rules! of_one_field {
    ($($kind:ident),* $(,)?) => {
        $(impl InAscii for $kind {
            fn in_ascii(&self) -> Self {
                let $kind(field) = self;
                $kind(field.in_ascii())
            }
        })*
    };
}

of_one_field!(Fold, Furrow);

impl InAscii for Wordmark {
    fn in_ascii(&self) -> Self {
        Wordmark
    }
}

/// A cell, its id marked again on its text in ASCII.
impl InAscii for Cell {
    fn in_ascii(&self) -> Self {
        let Cell { text, tone, id } = self;
        let parts = id.as_ref().and_then(|id| {
            let parts = [
                text.get(..id.start)?,
                text.get(id.clone())?,
                text.get(id.end..)?,
            ];
            Some(parts.map(|part| part.to_string().in_ascii()))
        });
        let Some([before, marked, after]) = parts else {
            return Cell {
                text: text.in_ascii(),
                tone: *tone,
                id: None,
            };
        };
        Cell {
            id: Some(before.len()..before.len() + marked.len()),
            text: format!("{before}{marked}{after}"),
            tone: *tone,
        }
    }
}

/// Each block in ASCII, as its kind is.
macro_rules! block_by_block {
    ($($variant:ident),* $(,)?) => {
        impl InAscii for Block {
            fn in_ascii(&self) -> Self {
                if let Block::Fields(fields) = self {
                    #[cfg(debug_assertions)]
                    for row in fields.rows() {
                        assert!(
                            row.label.is_ascii(),
                            "every word named in source must be written in ASCII: {}",
                            row.label
                        );
                    }
                }
                match self {
                    $(Block::$variant(block) => Block::$variant(block.in_ascii()),)*
                }
            }
        }
    };
}

block_by_block!(
    Headline,
    Furrow,
    Ribbon,
    Gist,
    Fields,
    Labelled,
    Table,
    Nodes,
    Runs,
    AtAGlance,
    Evidence,
    Said,
    Paths,
    Diffstat,
    Decision,
    Card,
    Desk,
    TypedAnswer,
    ChoiceList,
    WordChoice,
    Form,
    Survey,
    Checklist,
    Findings,
    Problem,
    Refusal,
    Next,
    SameAtAShell,
    Legend,
    KeyList,
    Attention,
    Noted,
    Title,
    Heading,
    Section,
    Fold,
    Prose,
    Note,
    Markdown,
    Marked,
    Concern,
    Diagram,
    Code,
    Lines,
    Rows,
    Feed,
    Meter,
    Wordmark,
    Horizon,
);

impl InAscii for Answer {
    fn in_ascii(&self) -> Self {
        match self {
            Answer::Command(command) => Answer::Command(command.in_ascii()),
            Answer::Key(binding) => Answer::Key(binding.in_ascii()),
            Answer::Elsewhere => Answer::Elsewhere,
            Answer::Unkeyed => Answer::Unkeyed,
        }
    }
}

impl InAscii for Tally {
    fn in_ascii(&self) -> Self {
        match self {
            Tally::Uncounted => Tally::Uncounted,
            Tally::Counted(counts) => Tally::Counted(counts.in_ascii()),
        }
    }
}

impl InAscii for Edge {
    fn in_ascii(&self) -> Self {
        match self {
            Edge::Age(age) => Edge::Age(age.in_ascii()),
            Edge::Command(command) => Edge::Command(command.in_ascii()),
        }
    }
}

impl InAscii for Chosen {
    fn in_ascii(&self) -> Self {
        match self {
            Chosen::Here { commands } => Chosen::Here {
                commands: commands.in_ascii(),
            },
            Chosen::OnTheForge { forge, elsewhere } => Chosen::OnTheForge {
                forge: forge.in_ascii(),
                elsewhere: elsewhere.in_ascii(),
            },
        }
    }
}

impl InAscii for CardBody {
    fn in_ascii(&self) -> Self {
        match self {
            CardBody::Choosing { choices, then } => CardBody::Choosing {
                choices: choices.in_ascii(),
                then: then.in_ascii(),
            },
            CardBody::Saying {
                choices,
                asks,
                typed,
                refused,
            } => CardBody::Saying {
                choices: choices.in_ascii(),
                asks: asks.in_ascii(),
                typed: typed.in_ascii(),
                refused: refused.in_ascii(),
            },
            CardBody::Round(rows) => CardBody::Round(rows.in_ascii()),
        }
    }
}

impl InAscii for RoundStanding {
    fn in_ascii(&self) -> Self {
        match self {
            RoundStanding::Answered(answer) => RoundStanding::Answered(answer.in_ascii()),
            RoundStanding::Typing { typed, refused } => RoundStanding::Typing {
                typed: typed.in_ascii(),
                refused: refused.in_ascii(),
            },
            RoundStanding::Picking {
                choices,
                filter,
                refused,
            } => RoundStanding::Picking {
                choices: choices.in_ascii(),
                filter: filter.in_ascii(),
                refused: refused.in_ascii(),
            },
            RoundStanding::Ahead => RoundStanding::Ahead,
        }
    }
}

impl InAscii for RailRow {
    fn in_ascii(&self) -> Self {
        match self {
            RailRow::Stop {
                lead,
                name,
                pointed,
            } => RailRow::Stop {
                lead: lead.in_ascii(),
                name: name.in_ascii(),
                pointed: *pointed,
            },
            RailRow::Tally { what, count, key } => RailRow::Tally {
                what: what.in_ascii(),
                count: *count,
                key: key.in_ascii(),
            },
            RailRow::Weighs(weighs) => RailRow::Weighs(weighs.in_ascii()),
        }
    }
}

impl InAscii for FootRow {
    fn in_ascii(&self) -> Self {
        match self {
            FootRow::Options { named, more } => FootRow::Options {
                named: named.in_ascii(),
                more: *more,
            },
            FootRow::Confirming(chosen) => FootRow::Confirming(chosen.in_ascii()),
            FootRow::Saying {
                chosen,
                asks,
                typed,
                refused,
            } => FootRow::Saying {
                chosen: chosen.in_ascii(),
                asks: asks.in_ascii(),
                typed: typed.in_ascii(),
                refused: refused.in_ascii(),
            },
        }
    }
}

impl InAscii for FormValue {
    fn in_ascii(&self) -> Self {
        match self {
            FormValue::Typed { typed, placeholder } => FormValue::Typed {
                typed: typed.in_ascii(),
                placeholder: placeholder.in_ascii(),
            },
            FormValue::Listed(choices) => FormValue::Listed(choices.in_ascii()),
            FormValue::Words(words) => FormValue::Words(words.in_ascii()),
        }
    }
}

impl Screen {
    /// This screen with every text it holds in ASCII, as a full-screen terminal drawn in the
    /// ASCII glyphs lays it out.
    pub fn in_ascii(&self) -> Screen {
        let Screen {
            trail,
            tally,
            about,
            main,
            side,
            meter,
            attention,
            noted,
            legend,
            anywhere,
            typed,
            overlay,
            title,
        } = self;
        Screen {
            trail: trail.in_ascii(),
            tally: tally.in_ascii(),
            about: about.in_ascii(),
            main: main.in_ascii(),
            side: side.in_ascii(),
            meter: meter.in_ascii(),
            attention: attention.in_ascii(),
            noted: noted.in_ascii(),
            legend: legend.in_ascii(),
            anywhere: anywhere.in_ascii(),
            typed: *typed,
            overlay: overlay.in_ascii(),
            title: title.in_ascii(),
        }
    }
}

#[cfg(test)]
mod tests;
