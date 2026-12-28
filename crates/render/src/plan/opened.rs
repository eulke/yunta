//! What a page says of a plan after its card: every step opened, what the plan touches, what its
//! cost pays for and where it comes from.
//!
//! The words of a step come in its [`StepPane`]. Its code and the files that prove it come from
//! the plan, and what a review or a person said of it from the gate that shows it. A line of code
//! keeps the number a note names it by.

use std::collections::{BTreeMap, BTreeSet};

use surco_core::{Block, KeyValueRow, ListItem, RichText, TextRun};
use surco_tokens::Tone;
use yunta_domain::document::{FindingSeverity, Part, TaskCriterion};
use yunta_domain::plan::card::{CostPane, PlanPanes, SourcesPane, StepPane, TouchRow, TouchesPane};
use yunta_domain::plan::{PlanChoice, PlanDocument, PlanPlace, PlanStep, PlannedChange};
use yunta_protocol::views::{BaseCriterionView, FindingView, NoteView};

use super::card::{list, paragraphs, sentences, subsection, Words};
use super::literal::{quoted, said, said_flat};
use super::{
    author_note_label, base_judgment_text, change_block, finding_severity_label, proof_block,
};
use crate::blocks::{col_left, section_of_words, table_block};
use crate::run_window::evidence::{finding_is_about, heading};

/// A plan with everything a page shows beside its card. A gate has notes and findings; a plan
/// read on its own has only what its proofs said.
pub(super) struct Opened<'a> {
    pub plan: &'a PlanDocument,
    pub panes: &'a PlanPanes,
    pub base_criteria: &'a [BaseCriterionView],
    pub proof_files: &'a BTreeMap<String, String>,
    pub findings: &'a [FindingView],
    pub notes: &'a [NoteView],
}

impl Opened<'_> {
    pub(super) fn steps(&self) -> impl Iterator<Item = Block> + '_ {
        let panes = self.panes.steps.iter();
        panes.filter_map(|pane| Some(self.step(self.plan.step(&pane.step.id)?, pane)))
    }

    /// What is said of a part that is not a step: the findings and the notes on it, what a choice
    /// answers, and what the checks of the whole plan said of the base.
    pub(super) fn beside(&self, part: &Part) -> Vec<Block> {
        let mut says = Vec::new();
        if *part == Part::Plan && !self.base_criteria.is_empty() {
            let judged = base_judgment_text(self.base_criteria);
            says.push(
                Words::new()
                    .quiet(&format!("Its checks: {judged}"))
                    .paragraph(),
            );
        }
        let findings = self.findings.iter().filter(|it| self.is_on(it, part));
        says.extend(findings.map(finding_line));
        let is_it = |choice: &&PlanChoice| matches!(part, Part::Choice { id } if *id == choice.id);
        let choice = self.plan.choices.iter().find(is_it);
        says.extend(choice.into_iter().flat_map(|it| &it.answers).map(|answer| {
            let line = Words::new().quiet("Answers: ").quiet(answer);
            line.paragraph()
        }));
        says.extend(self.notes_on(part));
        says
    }

    fn notes_on<'n>(&'n self, part: &'n Part) -> impl Iterator<Item = Block> + 'n {
        let notes = self.notes.iter().filter(move |note| note.part == *part);
        notes.map(note_line)
    }

    /// Whether a finding is about `part` and not about a step. A serious one that names no part
    /// this plan has is about the whole of it.
    fn is_on(&self, finding: &FindingView, part: &Part) -> bool {
        if self
            .plan
            .steps
            .iter()
            .any(|it| finding_is_about(finding, it))
        {
            return false;
        }
        let location = finding.location.as_deref().map(str::trim);
        let named = location.and_then(|at| PlanPlace::parse(at).ok());
        let serious = matches!(
            finding.severity,
            FindingSeverity::Major | FindingSeverity::Blocking
        );
        match named {
            Some(place) if place.part != Part::Plan => place.part == *part,
            _ => serious && *part == Part::Plan,
        }
    }

    fn step(&self, step: &PlanStep, pane: &StepPane) -> Block {
        let part = Part::Step {
            step: step.id.clone(),
        };
        let findings = self.findings.iter().filter(|it| finding_is_about(it, step));
        let mut says: Vec<Block> = findings.map(finding_line).collect();
        says.extend(self.notes_on(&part));
        says.extend(paragraphs(&pane.does));
        let about = pane.says.iter();
        let about = about.fold(Words::new(), |line, says| line.dot().quiet(says));
        says.extend((!about.is_empty()).then(|| about.paragraph()));
        says.extend(pane.wording.as_ref().map(|it| {
            Block::Callout {
                tone: Tone::Default,
                icon: None,
                title: Some(quoted(&it.title)),
                body: (it.text.lines().map(str::trim))
                    .filter(|line| !line.is_empty())
                    .map(|line| Block::paragraph(quoted(line)))
                    .collect(),
            }
        }));
        says.push(facts(step, pane));
        says.extend(pane.also.iter().map(|file| {
            let line = Words::new().strong(&file.heading).plain(": ");
            let line = line.code(&file.path).stop("");
            let line = file
                .why
                .iter()
                .fold(line, |line, why| line.plain(why).stop(why));
            let line = match &file.review {
                Some(review) => line.plain(review),
                None => line,
            };
            line.trimmed().paragraph()
        }));
        says.extend(self.changes(step, pane));
        says.extend(self.proven(step));
        section_of_words(
            Words::new()
                .heading(&pane.title)
                .dot()
                .code(part.to_string())
                .done(),
            says,
        )
    }

    /// What a step changes, file by file. A plan can show two pieces of one file, and what it
    /// says of a piece is often what the step does, which is just above.
    fn changes(&self, step: &PlanStep, pane: &StepPane) -> Vec<Block> {
        let mut files: Vec<(&str, Vec<&PlannedChange>)> = Vec::new();
        for change in &step.changes {
            match files.iter_mut().find(|(path, _)| *path == change.at) {
                Some((_, pieces)) => pieces.push(change),
                None => files.push((&change.at, vec![change])),
            }
        }
        let file = |(path, pieces): (&str, Vec<&PlannedChange>)| {
            let part = Part::Change {
                step: step.id.clone(),
                path: path.to_owned(),
            };
            let mut told = pane.does.as_str();
            let mut has_code = false;
            let mut shown = Vec::new();
            for piece in pieces {
                let code = piece.code.as_deref().filter(|it| !it.trim().is_empty());
                if code.is_none() || piece.what != told {
                    shown.push(Words::new().plain(&piece.what).paragraph());
                }
                told = &piece.what;
                has_code |= code.is_some();
                shown.extend(code.map(|code| change_block(path, code, &part, self.notes)));
            }
            if !has_code {
                shown.extend(self.notes_on(&part));
            }
            let title = Words::new().heading("Changes ").code(path).dot();
            subsection(title.code(part.to_string()), shown)
        };
        files.into_iter().map(file).collect()
    }

    /// What proves a step: what its checks said of the base, each check with its command, and
    /// the files of the proofs.
    fn proven(&self, step: &PlanStep) -> Vec<Block> {
        let part = Part::Proof {
            step: step.id.clone(),
        };
        let title = Words::new().heading(heading::PROOF).dot();
        let title = title.code(part.to_string());
        let mut says = Vec::new();
        let of_step = |check: &&BaseCriterionView| check.task_id == step.id.as_str();
        let checks: Vec<_> = self.base_criteria.iter().filter(of_step).collect();
        if let Some(reason) = &step.unproven {
            let line = Words::new()
                .strong("Nothing of its own fails today")
                .stop("");
            says.push(line.plain(reason).paragraph());
        } else if !checks.is_empty() {
            let judged = base_judgment_text(checks);
            says.push(Words::new().quiet(&judged).paragraph());
        }
        if !step.criteria.is_empty() {
            says.push(Block::List {
                ordered: true,
                items: step.criteria.iter().map(criterion).collect(),
            });
        }
        says.extend(self.notes_on(&part));
        let mut blocks = Vec::new();
        if !says.is_empty() {
            blocks.push(subsection(title, says));
        }
        blocks.extend(self.proof_files_of(step).into_iter().map(|(path, source)| {
            let part = Part::ProofFile {
                step: step.id.clone(),
                path: path.to_owned(),
            };
            let title = Words::new().heading("Proof ").code(path).dot();
            let shown = proof_block(path, source, &part, self.notes);
            subsection(title.code(part.to_string()), vec![shown])
        }));
        blocks
    }

    /// The files that prove a step. The ones no step names can prove any step an agent builds
    /// that names none.
    fn proof_files_of(&self, step: &PlanStep) -> Vec<(&str, &str)> {
        let own = self.proof_files_named_by(step);
        let of_nobody = |path: &str| {
            let mut steps = self.plan.steps.iter();
            step.is_built() && !steps.any(|it| self.proof_files_named_by(it).contains(path))
        };
        let files = self.proof_files.iter();
        files
            .filter(|(path, _)| match own.is_empty() {
                true => of_nobody(path),
                false => own.contains(path.as_str()),
            })
            .map(|(path, source)| (path.as_str(), source.as_str()))
            .collect()
    }

    fn proof_files_named_by<'s>(&'s self, step: &'s PlanStep) -> BTreeSet<&'s str> {
        let named = step.criteria.iter().flat_map(|it| match it {
            TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => proof.as_slice(),
            TaskCriterion::Gone { .. } => &[],
        });
        let checks = self.base_criteria.iter();
        let checks = checks.filter(|check| check.task_id == step.id.as_str());
        let named = named.chain(checks.flat_map(|check| &check.proof_files));
        named.map(String::as_str).collect()
    }
}

/// `[major] F-1: It never stops.`
fn finding_line(finding: &FindingView) -> Block {
    let severity = finding_severity_label(finding.severity);
    let line = Words::new().sign_of(finding.severity, &format!("[{severity}] "));
    let line = line.plain(&format!("{}: {}", finding.id, finding.summary));
    let line = if finding.settled {
        line.quiet(" (settled)")
    } else {
        line
    };
    line.paragraph()
}

/// `[your note] 2@left_out: Add it.` The place shows when the note is on some items of a part.
fn note_line(note: &NoteView) -> Block {
    let line = Words::new().quiet(&format!("[{}] ", author_note_label(&note.author)));
    let line = match note.passage {
        Some(_) => {
            let place = PlanPlace {
                part: note.part.clone(),
                passage: note.passage,
            };
            line.code(place.to_string()).quiet(": ")
        }
        None => line,
    };
    line.plain(&note.text).paragraph()
}

/// What is said of a step in a line each. What an agent reads and its author wrote go last.
fn facts(step: &PlanStep, pane: &StepPane) -> Block {
    let row = |name: &str, says: &str| KeyValueRow::new(name, said(says));
    let code = |name: &str, paths: &[String]| {
        let line = paths.iter().enumerate();
        let line = line.fold(Words::new(), |line, (at, path)| {
            let line = if at == 0 { line } else { line.quiet(", ") };
            line.code(path)
        });
        (!line.is_empty()).then(|| KeyValueRow::new(name, line.done()))
    };
    let mut rows: Vec<KeyValueRow> = Vec::new();
    rows.extend(pane.left_out.iter().map(|why| row("Left out", why)));
    rows.push(row("Undo", &pane.undo.says));
    rows.extend(pane.leaves.iter().map(|it| row(heading::LEAVES, it)));
    let risks = pane.risks.iter();
    rows.extend(risks.map(|it| row(heading::RISKS, it)));
    let choices = pane.choices.iter();
    rows.extend(choices.map(|it| row(heading::CHOICES, it)));
    rows.extend(code(heading::USES, &step.uses));
    rows.extend(code(heading::SCOPE, &step.scope));
    rows.extend(
        step.invariants
            .iter()
            .map(|it| row(heading::INVARIANTS, it)),
    );
    rows.extend(step.notes.iter().map(|it| row(heading::NOTES, it)));
    Block::KeyValue { rows }
}

fn criterion(criterion: &TaskCriterion) -> ListItem {
    let line = |proves: &str| Words::new().plain(proves).dot();
    match criterion {
        TaskCriterion::Cmd { cmd, proves, .. } => line(proves).code(cmd),
        TaskCriterion::Run { run, proves, .. } => line(proves).code(run.as_str()),
        TaskCriterion::Gone {
            gone,
            in_glob,
            proves,
        } => line(proves)
            .code(gone)
            .quiet(" is gone from ")
            .code(in_glob),
    }
    .item()
}

// What the whole plan touches, costs and comes from.

pub(super) fn touches(pane: &TouchesPane) -> Block {
    let table = |name: &str, rows: &[TouchRow], in_code: bool| {
        let rows = rows.iter().map(|row| {
            let what = match in_code {
                true => RichText::from(TextRun::plain(&row.what).code()),
                false => said(&row.what),
            };
            let note = row
                .note
                .iter()
                .fold(Words::new(), |line, it| line.plain(it));
            surco_core::TableRow::new(vec![said(&row.says), what, note.steps(&row.steps).done()])
        });
        let columns = vec![col_left(""), sentences(name), sentences("")];
        table_block(columns, rows.collect())
    };
    let mut says = Vec::new();
    if !pane.rows.is_empty() {
        says.push(table("File", &pane.rows, true));
    }
    if !pane.outside.is_empty() {
        says.push(table(heading::OUTSIDE, &pane.outside, false));
    }
    let nothing = pane.nothing_outside.iter();
    says.extend(nothing.map(|it| Words::new().plain(it).paragraph()));
    section_of_words(Words::new().heading(heading::TOUCHES).done(), says)
}

pub(super) fn cost(pane: &CostPane) -> Block {
    let rows = pane.rows.iter().map(|row| {
        let says = Words::new().plain(&row.amount).steps(&row.steps);
        KeyValueRow::new(said_flat(&row.what), says.done())
    });
    let rows: Vec<KeyValueRow> = rows.collect();
    let mut says = Vec::new();
    says.extend((!rows.is_empty()).then_some(Block::KeyValue { rows }));
    says.extend(
        pane.notes
            .iter()
            .map(|it| Words::new().plain(it).paragraph()),
    );
    section_of_words(Words::new().heading(&pane.title).done(), says)
}

/// Where a plan comes from, and `delivered`, the documents a gate shows with who wrote each.
pub(super) fn sources(pane: &SourcesPane, delivered: &[(&str, String)]) -> Block {
    let mut says = Vec::new();
    let lists = [(heading::READ, &pane.read), (heading::MISSED, &pane.missed)];
    for (name, texts) in lists {
        if !texts.is_empty() {
            says.push(Words::new().strong(name).paragraph());
            says.push(list(texts.iter().map(|it| Words::new().plain(it).item())));
        }
    }
    let by = pane.planned_by.iter();
    says.extend(by.map(|by| {
        let line = Words::new().quiet(heading::PLANNED_BY).quiet(" ");
        line.quiet(by).paragraph()
    }));
    says.extend(delivered.iter().map(|(document, by)| {
        let line = Words::new().code(*document).quiet(" written by ");
        line.quiet(by).paragraph()
    }));
    section_of_words(Words::new().heading(heading::SOURCES).done(), says)
}
