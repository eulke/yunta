//! What is open beside the thread, or over it: a task whole, the rest of a plan, a file the run
//! changed, what its reviewers found, the round before an answer, or the run's own record.
//!
//! Its rows are [`Item`]s, one for each thing the keys can be on. A text has one for each of its
//! rows, so a person goes down it a row at a time, and each carries the place a quote of it takes.
//! Code has one for each of its lines, whatever rows that line needs. What rests folded, as a
//! long stretch a change left alone, is one item that opens.
//!
//! Everything here is painted from what the daemon said, so a sheet is painted again when that
//! moves, when the pane has another width, or when something in it is folded another way.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use surco_tokens::Tone;
use yunta_domain::document::{split_lines, Part, Passage, TaskCriterion, TaskItem};
use yunta_domain::id::{DecisionId, Digest, FindingId, OptionId, TaskId};
use yunta_protocol::thread::{
    ChangedLineKind, RunPlan, ThreadEntryBody, ThreadTask, ThreadTaskState,
};
use yunta_protocol::views::{
    BaseCriterionView, DecisionView, FindingView, NoteState, NoteView, PartDiffState,
    WorkflowGraphView,
};
use yunta_render::plan::{
    finding_relates_to_task, finding_severity_label, fold_proof_file, CodeRow,
};
use yunta_render::run_window::Quoted;

use super::pen::Pen;
use super::record;
use super::thread::{self, choice_words, counts, notes_on, severity_tone};
use crate::state::run::evidence::{About, Aim, Evidence, Held, Item, ItemAct, Mark, Sheet, Shown};
use crate::state::run::laid::{Memo, Row};
use crate::state::run::RunScreen;

/// The unchanged lines that stay in sight on each side of a change: what a patch gives.
const AROUND_A_CHANGE: usize = 3;

/// Fewer unchanged lines than this take the room their fold would.
const WORTH_A_FOLD: usize = 6;

/// The cells what is under a thing with a name starts at.
const INSIDE: usize = 2;

/// The letters of a commit a person tells it by.
const SHORT_COMMIT: usize = 7;

/// What the app knows of the run besides what its window read.
#[derive(Clone, Copy)]
pub(super) struct Around<'a> {
    pub(super) graph: Option<&'a WorkflowGraphView>,
    /// Whether this machine shows what tokens cost. Unknown until its metrics are read.
    pub(super) prices: Option<bool>,
}

/// What the pane is called.
pub(super) fn title(screen: &RunScreen) -> String {
    let Some(open) = &screen.evidence else {
        return String::new();
    };
    match &open.about {
        About::Task { document, task } => {
            let held = task_of(screen, document, task);
            held.map_or_else(|| task.to_string(), |held| held.title.clone())
        }
        About::RestOfPlan { .. } => "The rest of the plan".to_string(),
        About::File { path } => path.clone(),
        About::Findings => "Findings".to_string(),
        About::RoundBefore { .. } => "The round before".to_string(),
        About::Record(_) => "Record".to_string(),
    }
}

/// The items of the open evidence, the ones of the last frame while nothing they show moved.
pub(super) fn sheet(
    screen: &RunScreen,
    memo: &mut Memo,
    around: Around<'_>,
    pen: Pen<'_>,
) -> Sheet {
    let Some(open) = &screen.evidence else {
        return Sheet::default();
    };
    // What an agent says at this time has a clock of its own.
    let live = match &open.about {
        About::Task { document, task } => task_of(screen, document, task)
            .filter(|task| task.state == ThreadTaskState::Working)
            .map(|_| (screen.now, screen.talk)),
        _ => None,
    };
    let shown = Shown {
        about: open.about.clone(),
        aim: open.aim.clone(),
        unfolded: open.unfolded.clone(),
        step: open.step.clone(),
        kind: open.kind.clone(),
        look: pen.look(),
        news: screen.news,
        live,
        notes: screen.window.notes(),
        quotes_as: screen.writing().map(|writing| writing.quotes_as),
        has_graph: around.graph.is_some(),
        prices: around.prices,
    };
    if screen.sheet.of.as_ref() == Some(&shown) {
        return screen.sheet.clone();
    }
    memo.begin(shown.look);
    let mut tells = Tells {
        screen,
        pen,
        open,
        items: Vec::new(),
    };
    match &open.about {
        About::Task { document, task } => tells.task(memo, document, task),
        About::RestOfPlan { document } => tells.rest_of_plan(document),
        About::File { path } => tells.file(path),
        About::Findings => tells.findings(),
        About::RoundBefore { decision } => tells.round_before(decision),
        About::Record(section) => record::tell(&mut tells, *section, around),
    }
    memo.end();
    Sheet {
        of: Some(shown),
        items: Arc::new(tells.items),
        height: screen.sheet.height,
    }
}

/// The task as the last card of its plan tells it.
fn task_of<'a>(screen: &'a RunScreen, document: &Digest, task: &TaskId) -> Option<&'a ThreadTask> {
    let entries = screen.entries().iter().rev();
    let mut plans = entries.filter_map(|entry| match &entry.body {
        ThreadEntryBody::Plan {
            document: of,
            tasks,
            ..
        } if of == document => Some(tasks),
        _ => None,
    });
    plans.next()?.iter().find(|held| held.id == *task)
}

/// The first letters of a commit.
pub(super) fn short_commit(commit: &str) -> String {
    commit.chars().take(SHORT_COMMIT).collect()
}

/// A sheet in the making.
pub(super) struct Tells<'a> {
    pub(super) screen: &'a RunScreen,
    pub(super) pen: Pen<'a>,
    pub(super) open: &'a Evidence,
    items: Vec<Item>,
}

/// One line of code, with the number a note names it by.
struct Code<'a> {
    /// `+`, `-`, a space, or `@` for the head of a stretch of a patch.
    sign: char,
    number: usize,
    text: &'a str,
}

impl<'a> Tells<'a> {
    // What every sheet is made of.

    fn item(&mut self, item: Item) {
        self.items.push(item);
    }

    /// An empty row, unless there is one already or nothing before it.
    pub(super) fn space(&mut self) {
        let is_space = |item: &Item| item.still && item.rows.iter().all(|row| row.width() == 0);
        if self.items.last().is_some_and(|last| !is_space(last)) {
            self.item(Item {
                rows: vec![Line::default()],
                still: true,
                ..Item::default()
            });
        }
    }

    /// The name of what follows.
    pub(super) fn heading(&mut self, words: &str) {
        self.space();
        self.item(Item {
            rows: self.pen.bold(words),
            still: true,
            ..Item::default()
        });
    }

    /// An item for each row, all of them the same place.
    pub(super) fn lines(&mut self, lines: Vec<Line<'static>>, mark: Option<&Mark>) {
        for line in lines {
            let still = line.width() == 0;
            self.item(Item {
                rows: vec![line],
                mark: mark.filter(|_| !still).cloned(),
                does: None,
                still,
            });
        }
    }

    pub(super) fn say(&mut self, words: &str) {
        self.lines(self.pen.body(words), None);
    }

    pub(super) fn quiet(&mut self, words: &str) {
        self.lines(self.pen.muted(words), None);
    }

    pub(super) fn toned(&mut self, words: &str, tone: Tone) {
        self.lines(self.pen.prose(words, self.pen.theme.tone(tone)), None);
    }

    /// Something to press, in a row of its own.
    pub(super) fn act(&mut self, words: &str, does: ItemAct) {
        let link = self.pen.theme.tone(Tone::Accent);
        self.item(Item {
            rows: self.pen.prose(words, link),
            does: Some(does),
            ..Item::default()
        });
    }

    /// `rows` as one thing to press.
    pub(super) fn press(&mut self, rows: Vec<Line<'static>>, does: ItemAct) {
        self.item(Item {
            rows,
            does: Some(does),
            ..Item::default()
        });
    }

    /// A row the keys go over.
    pub(super) fn still(&mut self, row: Line<'static>) {
        self.item(Item {
            rows: vec![row],
            still: true,
            ..Item::default()
        });
    }

    /// Rows of the thread, each doing here what it does there.
    fn rows(&mut self, rows: impl IntoIterator<Item = Row>) {
        for row in rows {
            let still = row.is_blank();
            let stop = row.spots.into_iter().next().map(|spot| spot.stop);
            self.item(Item {
                rows: vec![row.line],
                mark: None,
                does: stop.map(ItemAct::Press),
                still,
            });
        }
    }

    /// The notes of the person on a place, under it.
    fn notes(&mut self, part: &Part, line: Option<u32>) {
        self.rows(notes_on(self.screen, self.pen, part, line));
    }

    /// Things in a list, one after another, each a place when `part` is one that counts them.
    pub(super) fn list(&mut self, title: &str, items: &[String], part: Option<(&Part, &Digest)>) {
        if items.is_empty() {
            return;
        }
        self.heading(title);
        for (at, words) in items.iter().enumerate() {
            let line = u32::try_from(at + 1).ok();
            let mark = part.map(|(part, document)| Mark {
                part: part.clone(),
                document: Some(document.clone()),
                line,
                removed: false,
                words: words.clone(),
            });
            let pen = self.pen.narrower(INSIDE);
            let sign = Span::styled(format!("{} ", self.pen.theme.sep()), self.pen.theme.muted());
            let rows = super::pen::after(sign, pen.body(words));
            self.item(Item {
                rows: rows.into_iter().map(|row| row.line).collect(),
                mark,
                does: None,
                still: false,
            });
            if let Some((part, _)) = part {
                self.notes(part, line);
            }
        }
    }

    /// What was read, or how the reading goes in its place.
    pub(super) fn read<T>(&mut self, held: Option<&'a Held<T>>, what: &str) -> Option<&'a T> {
        if let Some(error) = held.and_then(|held| held.problem.as_ref()) {
            let says = format!("Could not read {what}. {}", error.fix);
            self.toned(&says, Tone::Danger);
            self.act("Try again", ItemAct::TryAgain);
        }
        let here = held.and_then(|held| held.here.as_ref());
        if here.is_none() && held.is_none_or(|held| held.problem.is_none()) {
            self.quiet(&format!("Reading {what}…"));
        }
        here
    }

    // Code.

    /// The first cells of a line of code: its number and its sign.
    fn code_line(
        &mut self,
        line: &Code<'_>,
        digits: usize,
        part: &Part,
        document: Option<&Digest>,
    ) {
        let theme = self.pen.theme;
        let style = match line.sign {
            '+' => theme.diff_added(false),
            '-' => theme.diff_removed(false),
            '@' => theme.muted(),
            _ => theme.body(),
        };
        let sign = if line.sign == '@' { ' ' } else { line.sign };
        let head = format!("{:>digits$} ", line.number);
        let before = head.len() + INSIDE;
        let pen = self.pen.narrower(before);
        let mut text = pen.verbatim(line.text, style);
        if text.is_empty() {
            text.push(Line::styled(String::new(), style));
        }
        let mut first = true;
        for row in &mut text {
            let (number, sign) = if std::mem::take(&mut first) {
                (head.clone(), format!("{sign} "))
            } else {
                (" ".repeat(head.len()), " ".repeat(INSIDE))
            };
            row.spans.insert(0, Span::styled(sign, style));
            row.spans.insert(0, Span::styled(number, theme.muted()));
        }
        let number = u32::try_from(line.number).ok();
        self.item(Item {
            rows: text,
            mark: Some(Mark {
                part: part.clone(),
                document: document.cloned(),
                line: number,
                removed: line.sign == '-' && matches!(part, Part::ChangedFile { .. }),
                words: line.text.to_string(),
            }),
            does: None,
            still: false,
        });
        self.notes(part, number.filter(|_| line.sign != '-'));
    }

    /// A stretch that rests folded, until somebody opens it.
    fn folded(&mut self, name: String, says: &str) {
        let says = self.pen.clean(&format!("… {says}"));
        self.item(Item {
            rows: self.pen.muted(&says),
            does: Some(ItemAct::Fold(name)),
            ..Item::default()
        });
    }

    /// The lines of `part` that a person was taken to or wrote about, which no fold hides.
    fn in_sight(&self, part: &Part) -> BTreeSet<usize> {
        let aimed = self.open.aim.iter().filter(|aim| aim.part == *part);
        let aimed = aimed.filter_map(|aim| aim.line).map(|line| line as usize);
        let notes = self.screen.window.notes().into_iter();
        let noted = notes
            .filter(|note| note.part == *part)
            .filter_map(|note| note.passage)
            .flat_map(|at: Passage| at.start as usize..=at.end as usize);
        aimed.chain(noted).collect()
    }

    fn code(&mut self, lines: &[Code<'_>], part: &Part, document: Option<&Digest>) {
        let digits = digits(lines.iter().map(|line| line.number));
        for line in lines {
            self.code_line(line, digits, part, document);
        }
    }

    /// The code a plan proposes, painted as a patch only when it is one: a line of Markdown or of
    /// a list starts with a sign too.
    fn planned_code(&mut self, code: &str, part: &Part, document: &Digest) {
        let lines = split_lines(code);
        let has = |head: &str| lines.iter().any(|line| line.starts_with(head));
        let is_patch = lines.iter().any(|line| is_hunk(line)) || (has("--- ") && has("+++ "));
        let lines: Vec<Code<'_>> = (lines.iter().enumerate())
            .map(|(at, line)| {
                let heads = ["--- ", "+++ "];
                let (sign, text) = if !is_patch {
                    (' ', *line)
                } else if is_hunk(line) || heads.iter().any(|head| line.starts_with(head)) {
                    ('@', *line)
                } else if let Some(text) = line.strip_prefix('+') {
                    ('+', text)
                } else if let Some(text) = line.strip_prefix('-') {
                    ('-', text)
                } else {
                    (' ', line.strip_prefix(' ').unwrap_or(line))
                };
                Code {
                    sign,
                    number: at + 1,
                    text,
                }
            })
            .collect();
        self.code(&lines, part, Some(document));
        self.notes(part, None);
    }

    /// The lines of a proof, with the functions of it that are no test folded.
    fn proof_file(&mut self, path: &str, source: &str, part: &Part, document: &Digest) {
        let opened = self.open.unfolded.iter();
        let opened = opened.filter_map(|name| name.strip_prefix(path)?.strip_prefix(':'));
        let mut open: BTreeSet<usize> = opened.filter_map(|line| line.parse().ok()).collect();
        open.extend(self.in_sight(part));
        let digits = digits([split_lines(source).len()]);
        let mut next = 1;
        for row in fold_proof_file(path, source, &open) {
            match row {
                CodeRow::Source { number, text, .. } => {
                    let line = Code {
                        sign: ' ',
                        number,
                        text: &text,
                    };
                    self.code_line(&line, digits, part, Some(document));
                    next = number + 1;
                }
                CodeRow::Folded { summary } => self.folded(format!("{path}:{next}"), &summary),
            }
        }
        self.notes(part, None);
    }

    /// The lines of a file the run changed, with what it left alone far from a change folded.
    fn change(&mut self, lines: &[Code<'_>], part: &Part) {
        let digits = digits(lines.iter().map(|line| line.number));
        let in_sight = self.in_sight(part);
        let changed: Vec<usize> = (lines.iter().enumerate())
            .filter(|(_, line)| line.sign != ' ')
            .map(|(at, _)| at)
            .collect();
        let mut at = 0;
        while let Some(line) = lines.get(at) {
            // Everything from here to the next change, less what stays around it.
            let next = changed.partition_point(|changed| *changed < at);
            let end = match changed.get(next) {
                Some(change) => change.saturating_sub(AROUND_A_CHANGE),
                None => lines.len(),
            };
            let after = next
                .checked_sub(1)
                .and_then(|before| changed.get(before))
                .map_or(0, |change| change + 1 + AROUND_A_CHANGE);
            let hidden = lines.get(at..end).unwrap_or_default();
            let name = format!("{}", line.number);
            let folds = line.sign == ' '
                && at >= after
                && hidden.len() >= WORTH_A_FOLD
                && !hidden.iter().any(|line| in_sight.contains(&line.number))
                && !self.open.unfolded.contains(&name);
            if folds {
                self.folded(name, &format!("{} unchanged lines", hidden.len()));
                at = end;
                continue;
            }
            // What was opened, or is too short to fold, goes whole.
            let whole = if at >= after { end.max(at + 1) } else { at + 1 };
            for line in lines.get(at..whole).unwrap_or_default() {
                self.code_line(line, digits, part, None);
            }
            at = whole;
        }
    }

    // A task.

    fn task(&mut self, memo: &mut Memo, document: &Digest, id: &TaskId) {
        let Some(task) = task_of(self.screen, document, id) else {
            self.quiet("No plan of this run has it.");
            return;
        };
        let held = self.screen.reads.plans.get(document);
        let here = held.and_then(|held| held.here.as_ref());
        let planned = here.and_then(|plan| planned(plan, id));
        let part = Part::Task { task: id.clone() };
        let mark = Mark {
            part: part.clone(),
            document: Some(document.clone()),
            line: None,
            removed: false,
            words: task.title.clone(),
        };
        self.lines(self.pen.body(&proof_says(task)), Some(&mark));
        if let Some(why) = planned.and_then(|planned| planned.unproven.as_deref()) {
            self.lines(self.pen.muted(why), Some(&mark));
        }
        self.notes(&part, None);
        if let Some(plan) = self.read(held, "the plan") {
            match planned {
                Some(planned) => self.planned_task(document, plan, planned),
                None => self.quiet("This plan does not have the task."),
            }
        }
        if task.sessions.is_empty() {
            return;
        }
        self.heading("What its agent said");
        let last = task.sessions.last();
        for session in &task.sessions {
            let works = task.state == ThreadTaskState::Working && Some(session) == last;
            let pieces = thread::talk(self.screen, memo, self.pen, session, works);
            for piece in pieces {
                self.rows(piece.rows.iter().cloned());
            }
        }
    }

    fn planned_task(&mut self, document: &Digest, plan: &'a RunPlan, task: &'a TaskItem) {
        self.what_proves_it(document, plan, task);
        for (at, change) in task.changes.iter().enumerate() {
            if at == 0 {
                self.heading("What it changes");
            } else {
                self.space();
            }
            let part = Part::Change {
                task: task.id.clone(),
                path: change.at.clone(),
            };
            let named = self.pen.verbatim(&change.at, self.pen.theme.primary());
            self.lines(named, None);
            match &change.code {
                Some(code) => {
                    self.say(&change.what);
                    self.planned_code(code, &part, document);
                }
                // A change with no code is quoted by its own words.
                None => {
                    for (at, words) in split_lines(&change.what).into_iter().enumerate() {
                        let line = u32::try_from(at + 1).ok();
                        let mark = Mark {
                            part: part.clone(),
                            document: Some(document.clone()),
                            line,
                            removed: false,
                            words: words.to_string(),
                        };
                        self.lines(self.pen.body(words), Some(&mark));
                        self.notes(&part, line);
                    }
                    self.notes(&part, None);
                }
            }
        }
        let about: Vec<&FindingView> = (findings_of(self.screen).into_iter())
            .filter(|finding| !finding.settled && finding_relates_to_task(finding, task))
            .collect();
        for (at, finding) in about.into_iter().enumerate() {
            if at == 0 {
                self.heading("Findings");
            }
            self.rows(thread::finding_rows(self.pen, "", finding));
        }
        let titles: BTreeMap<&TaskId, &str> = (plan.plan.tasks.iter())
            .map(|task| (&task.id, task.title.as_str()))
            .collect();
        let waits: Vec<String> = (task.depends_on.iter())
            .map(|one| {
                titles
                    .get(one)
                    .map_or(one.to_string(), |title| (*title).to_string())
            })
            .collect();
        self.list("What it keeps true", &task.invariants, None);
        self.list("Where it may write", &task.scope, None);
        self.list("What it waits for", &waits, None);
        self.list("What it uses", &task.uses, None);
        if let Some(notes) = &task.notes {
            self.heading("For its agent");
            self.say(notes);
        }
    }

    fn what_proves_it(&mut self, document: &Digest, plan: &'a RunPlan, task: &'a TaskItem) {
        let judged: Vec<&BaseCriterionView> = (plan.base_criteria.iter())
            .filter(|one| one.task_id == task.id.as_str())
            .collect();
        let part = Part::Proof {
            task: task.id.clone(),
        };
        let mut files: Vec<&String> = Vec::new();
        for (at, criterion) in task.criteria.iter().enumerate() {
            if at == 0 {
                self.heading("What proves it");
            }
            let (proves, command, proof) = said_by(criterion);
            files.extend(proof);
            let on_the_base = format!(":c{}", at + 1);
            let on_the_base = judged
                .iter()
                .find(|one| one.criterion_id.ends_with(&on_the_base));
            let theme = self.pen.theme;
            let pen = self.pen.narrower(INSIDE);
            let sign = Span::styled(format!("{} ", theme.sep()), theme.muted());
            let mut rows = super::pen::after(sign, pen.body(proves));
            let code = Style {
                fg: theme.primary().fg,
                ..theme.muted()
            };
            rows.extend(super::pen::indented(INSIDE, pen.verbatim(&command, code)));
            if let Some(judged) = on_the_base {
                rows.extend(super::pen::indented(INSIDE, pen.muted(&base_says(judged))));
            }
            self.item(Item {
                rows: rows.into_iter().map(|row| row.line).collect(),
                mark: Some(Mark {
                    part: part.clone(),
                    document: Some(document.clone()),
                    line: None,
                    removed: false,
                    words: proves.to_string(),
                }),
                does: None,
                still: false,
            });
        }
        self.notes(&part, None);
        files.extend(judged.iter().flat_map(|one| &one.proof_files));
        let mut shown: BTreeSet<&String> = BTreeSet::new();
        for path in files {
            let Some(source) = plan.proof_files.get(path).filter(|_| shown.insert(path)) else {
                continue;
            };
            self.space();
            self.lines(self.pen.verbatim(path, self.pen.theme.primary()), None);
            let part = Part::ProofFile {
                task: task.id.clone(),
                path: path.clone(),
            };
            self.proof_file(path, source, &part, document);
        }
    }

    // The rest of a plan.

    fn rest_of_plan(&mut self, document: &Digest) {
        let held = self.screen.reads.plans.get(document);
        let Some(read) = self.read(held, "the plan") else {
            return;
        };
        let plan = &read.plan;
        let texts: Vec<&String> = [&plan.description, &plan.design]
            .into_iter()
            .flatten()
            .collect();
        let about_all = |words: &String| Mark {
            part: Part::Plan,
            document: Some(document.clone()),
            line: None,
            removed: false,
            words: words.clone(),
        };
        if let Some(whole) = texts.last() {
            self.heading("How it works");
            let mark = about_all(whole);
            for text in &texts {
                self.space();
                self.lines(self.pen.body(text), Some(&mark));
            }
        } else {
            let mark = about_all(&plan.summary);
            self.lines(self.pen.body(&plan.summary), Some(&mark));
        }
        self.notes(&Part::Plan, None);
        for (at, shape) in plan.shapes.iter().enumerate() {
            if at == 0 {
                self.heading("Shapes");
            }
            self.say(&format!("`{}` in `{}`", shape.name, shape.file));
            if let Some(code) = &shape.code {
                let part = Part::Shape {
                    name: shape.name.clone(),
                };
                self.planned_code(code, &part, document);
            }
        }
        for (at, choice) in plan.choices.iter().enumerate() {
            if at == 0 {
                self.heading("Choices made for you");
            } else {
                self.space();
            }
            let part = Part::Choice {
                id: choice.id.clone(),
            };
            let mark = Mark {
                part: part.clone(),
                document: Some(document.clone()),
                line: None,
                removed: false,
                words: choice.choice.clone(),
            };
            self.lines(self.pen.muted(&choice.question), None);
            self.lines(self.pen.bold(&choice.choice), Some(&mark));
            self.lines(choice_words(self.pen, choice), Some(&mark));
            self.notes(&part, None);
        }
        self.list(
            "Out of scope",
            &plan.out_of_scope,
            Some((&Part::OutOfScope, document)),
        );
        self.list("Risks", &plan.risks, Some((&Part::Risks, document)));
        self.heading("Its proofs");
        self.say(&proofs_say(read));
        if let Some(by) = prepared_by(self.screen, document) {
            self.space();
            self.quiet(&format!("Prepared by {by}"));
        }
    }

    // A file.

    fn file(&mut self, path: &str) {
        let held = self.screen.reads.files.get(path);
        let Some(changes) = self.read(held, "the change") else {
            return;
        };
        if let Some(why) = &changes.unavailable {
            self.quiet(why);
            return;
        }
        let Some(file) = changes.files.iter().find(|file| file.path == path) else {
            self.quiet("This run does not change the file.");
            return;
        };
        let mut row = counts(self.pen, file.added, file.removed);
        if let Some(before) = &file.previous_path {
            let says = self.pen.clean(&format!(" · moved from {before}"));
            row = row.say(says, self.pen.theme.muted());
        }
        self.lines(vec![self.pen.end(row).line], None);
        if file.lines.is_empty() {
            self.quiet("It has no lines to show: only its name, its mode or its bytes changed.");
            return;
        }
        self.space();
        let part = Part::ChangedFile {
            path: path.to_string(),
        };
        let lines: Vec<Code<'_>> = (file.lines.iter())
            .map(|line| {
                let (sign, number) = match line.kind {
                    ChangedLineKind::Context => (' ', line.new),
                    ChangedLineKind::Added => ('+', line.new),
                    ChangedLineKind::Removed => ('-', line.old),
                };
                Code {
                    sign,
                    number: number.unwrap_or_default(),
                    text: &line.text,
                }
            })
            .collect();
        self.change(&lines, &part);
        self.notes(&part, None);
        if file.cut > 0 {
            self.space();
            self.quiet(&format!(
                "{} more lines are left out. Read the whole file in the run's branch.",
                record::grouped(file.cut as u64)
            ));
        }
    }

    // What the reviewers found.

    fn findings(&mut self) {
        let mut findings = findings_of(self.screen);
        if findings.is_empty() {
            self.quiet("No reviewer found anything.");
            return;
        }
        // The open ones first, each kind in the order it was found.
        findings.sort_by_key(|finding| finding.settled);
        for finding in findings {
            self.space();
            self.finding(finding);
        }
    }

    fn finding(&mut self, finding: &FindingView) {
        let theme = self.pen.theme;
        let id = FindingId::parse(&finding.id).ok();
        let part = id.map(|id| Part::Finding { id });
        let mark = part.clone().map(|part| Mark {
            part,
            document: None,
            line: None,
            removed: false,
            words: finding.summary.clone(),
        });
        let severity = finding_severity_label(finding.severity);
        let settled = if finding.settled { " · settled" } else { "" };
        let head = (self.pen.row())
            .say(severity, theme.tone(severity_tone(finding.severity)))
            .gap(1)
            .say(
                self.pen.clean(&format!("{}{settled}", finding.id)),
                theme.muted(),
            );
        self.lines(vec![self.pen.end(head).line], mark.as_ref());
        self.lines(self.pen.bold(&finding.summary), mark.as_ref());
        if let Some(detail) = &finding.detail {
            self.lines(self.pen.body(detail), mark.as_ref());
        }
        if let Some(at) = &finding.location {
            match place_in_a_change(self.screen, at) {
                Some(open) => self.act(at, ItemAct::Open(Box::new(open))),
                None => self.quiet(at),
            }
        }
        if let Some(check) = &finding.proposed_criterion {
            let says = format!("It proposes to check: {check}");
            self.lines(self.pen.muted(&says), mark.as_ref());
        }
        if let Some(answer) = &finding.answer {
            self.lines(
                self.pen.muted(&format!("Answered: {answer}")),
                mark.as_ref(),
            );
        }
        if let Some(part) = &part {
            self.notes(part, None);
        }
    }

    // The round before.

    fn round_before(&mut self, decision: &DecisionId) {
        let held = self.screen.reads.rounds.get(decision);
        let Some(view) = self.read(held, "the round before") else {
            return;
        };
        let Some(before) = &view.previous_round else {
            self.quiet("Nothing came before this round.");
            return;
        };
        let took = option_words(view, &before.option_taken);
        self.lines(self.pen.bold(&took), None);
        if let Some(text) = &before.answer_text {
            self.say(text);
        }
        for (at, note) in before.notes.iter().enumerate() {
            if at == 0 {
                self.heading("What became of each note");
            } else {
                self.space();
            }
            self.what_became_of(note);
        }
        let stands = |state: &PartDiffState| *state == PartDiffState::Stands;
        let changed = before.part_changes.iter();
        let (stay, moved): (Vec<_>, Vec<_>) = changed.partition(|(_, state)| stands(state));
        let mut says: Vec<String> = (moved.into_iter())
            .map(|(part, state)| {
                let part = part.replacen(':', " ", 1).replace('_', " ");
                format!("{part} · {}", came_of_it(*state))
            })
            .collect();
        says.extend(match stay.len() {
            0 => None,
            1 => Some("1 more stands as it was".to_string()),
            several => Some(format!("{several} more stand as they were")),
        });
        self.list("What changed since", &says, None);
    }

    fn what_became_of(&mut self, note: &NoteView) {
        let place = Quoted {
            part: note.part.clone(),
            passage: note.passage,
            document: None,
            removed: false,
            words: String::new(),
        };
        let status = note.passage_status.map(came_of_it);
        let status = status
            .map(|status| format!(" · {status}"))
            .unwrap_or_default();
        self.quiet(&format!("{}{status}", place.place()));
        self.say(&note.text);
        self.quiet(&note.author);
        if note.state == NoteState::ReachedNoSession {
            self.toned("No agent read it.", Tone::Warning);
        }
        for answer in &note.answers {
            let (followed, tone) = if answer.followed {
                ("Followed", Tone::Default)
            } else {
                ("Not followed", Tone::Warning)
            };
            let commit = answer.commit.as_deref().map(short_commit);
            let commit = commit
                .map(|commit| format!(" in {commit}"))
                .unwrap_or_default();
            let lost = if answer.work_not_kept {
                " Its work was not kept."
            } else {
                ""
            };
            self.toned(&format!("{followed}{commit}: {}{lost}", answer.text), tone);
        }
    }
}

/// The cells the longest of `numbers` takes.
fn digits(numbers: impl IntoIterator<Item = usize>) -> usize {
    let last = numbers.into_iter().max().unwrap_or(0);
    last.to_string().len()
}

/// `@@ -1,4 +1,6 @@`
fn is_hunk(line: &str) -> bool {
    line.strip_prefix("@@ -")
        .is_some_and(|rest| rest.contains(" @@"))
}

fn planned<'a>(plan: &'a RunPlan, task: &TaskId) -> Option<&'a TaskItem> {
    plan.plan.tasks.iter().find(|held| held.id == *task)
}

fn proof_says(task: &ThreadTask) -> String {
    let commit = task.commit.as_deref();
    match task.proof.as_str() {
        "no proof" => {
            "It has no proof. Nothing but a reader can tell whether it is done.".to_string()
        }
        "with a proof" => {
            "Nobody has judged its proof yet. The task closes when it passes.".to_string()
        }
        "proof fails today" => "Its proof fails today. The task closes when it passes.".to_string(),
        "proof passes" => {
            let since = commit.map(|commit| format!(" since commit {commit}"));
            format!("Its proof passes{}.", since.unwrap_or_default())
        }
        proof => {
            let at = commit.map(|commit| format!(", at commit {commit}"));
            format!("Its {proof}{}.", at.unwrap_or_default())
        }
    }
}

/// What a criterion proves, how, and the files that do.
fn said_by(criterion: &TaskCriterion) -> (&str, String, &[String]) {
    match criterion {
        TaskCriterion::Cmd {
            cmd, proves, proof, ..
        } => (proves, cmd.clone(), proof),
        TaskCriterion::Run {
            run, proves, proof, ..
        } => (proves, run.to_string(), proof),
        TaskCriterion::Gone {
            gone,
            in_glob,
            proves,
        } => (proves, format!("no {gone} in {in_glob}"), &[]),
    }
}

fn base_says(judged: &BaseCriterionView) -> String {
    let says = match judged.base_status.as_str() {
        "pending" => "Nobody has judged it yet",
        "red" => "Fails before the work",
        "green" => "Passes before the work",
        "skipped" => "Skipped before the work",
        "no_result" => "Gave no result before the work",
        other => other,
    };
    if judged.is_guard {
        format!("{says}. It has to keep passing.")
    } else {
        says.to_string()
    }
}

fn proofs_say(read: &RunPlan) -> String {
    let tasks = &read.plan.tasks;
    let proven = (tasks.iter())
        .filter(|task| !task.criteria.is_empty() && task.unproven.is_none())
        .count();
    let noun = if tasks.len() == 1 {
        "task has"
    } else {
        "tasks have"
    };
    let says = format!("{proven} of {} {noun} a proof.", tasks.len());
    let count = |status: &str| {
        let judged = read.base_criteria.iter();
        judged.filter(|one| one.base_status == status).count()
    };
    let known = [
        (count("red"), "fail before the work"),
        (count("green"), "pass before it"),
        (count("pending"), "wait for somebody to judge them"),
    ];
    let known: Vec<String> = (known.into_iter())
        .filter(|(some, _)| *some > 0)
        .map(|(some, words)| format!("{some} {words}"))
        .collect();
    if known.is_empty() {
        says
    } else {
        format!("{says} Of their checks, {}.", known.join(", "))
    }
}

/// Who wrote the plan: the last step of its node before it.
fn prepared_by<'a>(screen: &'a RunScreen, document: &Digest) -> Option<&'a str> {
    let entries = screen.entries();
    let (at, node) =
        (entries.iter().enumerate().rev()).find_map(|(at, entry)| match &entry.body {
            ThreadEntryBody::Plan {
                document: of, node, ..
            } if of == document => Some((at, node)),
            _ => None,
        })?;
    let before = entries.iter().take(at).rev();
    let mut steps = before.filter_map(|entry| match &entry.body {
        ThreadEntryBody::Step { node: of, by, .. } if of == node => Some(by.as_deref()),
        _ => None,
    });
    steps.next()?
}

/// Every finding of the run as its last review left it, in the order they were found.
fn findings_of(screen: &RunScreen) -> Vec<&FindingView> {
    let mut findings: Vec<&FindingView> = Vec::new();
    for entry in screen.entries() {
        let ThreadEntryBody::Step { findings: of, .. } = &entry.body else {
            continue;
        };
        for finding in of {
            match findings.iter_mut().find(|held| held.id == finding.id) {
                Some(held) => *held = finding,
                None => findings.push(finding),
            }
        }
    }
    findings
}

/// The evidence that shows `at`, when the run changed the file it is in.
fn place_in_a_change(screen: &RunScreen, at: &str) -> Option<Evidence> {
    let (path, line) = match at.rsplit_once(':') {
        Some((path, lines)) => {
            let first = lines.split('-').next().unwrap_or(lines);
            first
                .parse()
                .map_or((at, None), |line: u32| (path, Some(line)))
        }
        None => (at, None),
    };
    let is_changed = screen.entries().iter().any(|entry| match &entry.body {
        ThreadEntryBody::Changes { files, .. } => files.iter().any(|file| file.path == path),
        _ => false,
    });
    let about = About::File {
        path: path.to_string(),
    };
    is_changed.then(|| match line {
        Some(line) => {
            let aim = Aim {
                part: Part::ChangedFile {
                    path: path.to_string(),
                },
                line: Some(line),
                removed: false,
            };
            Evidence::at(about, aim)
        }
        None => Evidence::new(about),
    })
}

const fn came_of_it(state: PartDiffState) -> &'static str {
    match state {
        PartDiffState::New => "new",
        PartDiffState::Changed => "changed",
        PartDiffState::Gone => "gone",
        PartDiffState::Stands => "stands as it was",
        PartDiffState::Settled => "settled",
    }
}

/// The option as the daemon words it, else its id in sentence case.
fn option_words(view: &DecisionView, option: &OptionId) -> String {
    let labelled = view.menu.iter().find(|entry| entry.option == *option);
    if let Some(label) = labelled.and_then(|entry| entry.label.clone()) {
        return label;
    }
    let spaced = option.as_str().replace(['_', '-'], " ");
    let mut letters = spaced.chars();
    let first = letters.next().map(|first| first.to_uppercase().to_string());
    first.unwrap_or_default() + letters.as_str()
}
