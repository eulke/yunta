//! The card of a plan as text, for who reads it in a command, through MCP or in a comment.
//!
//! [`section_of`] writes a [`PlanCard`] block by block, in the order the card gives. It decides
//! how each kind of block looks as text and nothing else: the words, the numbers and what shows
//! at each moment of a run come in the card. Links stay out, because a text has all its parts in
//! front and nothing to press.
//!
//! What a screen says with a mark or a colour is said here in words or with a sign, because a
//! terminal can have no colour and Markdown has none.
//!
//! A reader who can write on a part needs its address, which is how a note names it from a
//! command, a tool or a comment. Each part then ends with it, once.
//!
//! To write a new kind of block, add it to `Page::block`. Set the texts of the plan with
//! `literal`, never as they come: a page of Markdown escapes nothing.

use std::fmt::Display;

use surco_core::{
    Block, CodeLine, ColumnWidth, HeadingLevel, IconKind, KeyValueRow, ListItem, RichText,
    TableColumn, TableRow, TextRun,
};
use surco_tokens::Tone;
use yunta_domain::document::{FindingSeverity, Part};
use yunta_domain::id::Timestamp;
use yunta_domain::plan::card::{
    ChoiceView, DiffersRow, FirstRow, FollowView, LimitGroup, LimitRow, MoneyView, OptionView,
    OutcomeRow, OutcomeStands, Painted, PlanBlock, PlanBlockBody, PlanCard, PlanFact, PlanLink,
    PlanStepState, PlanTarget, RiskRow, SinceRow, StepLine, StepRef, StepRow, StepsView,
    TitledParts, UndoLook, Worded,
};
use yunta_domain::plan::figures::is_a_sentence;
use yunta_domain::plan::PlanPlace;

use super::drawing::{self, Ink, Runs};
use super::literal::{said, said_flat, said_like};
use crate::blocks::table_block;
use crate::run_window::due;
use crate::words::listed;

/// The words every screen puts beside the ones of the daemon.
pub mod sign {
    /// Beside what this round changed.
    pub const CHANGED: &str = "changed";
    /// Beside a result that gets worse than today, which the plan accepts.
    pub const WORSE: &str = "worse";
    /// Beside what the plan leaves out and nothing protects.
    pub const UNPROTECTED: &str = "leaves a risk";
}

/// How wide a drawing is: the least that sets side by side what a person compares, and what an
/// 80-column terminal and the code of a comment show whole.
const DRAWING: usize = drawing::WIDE;
/// The fewest columns a drawing is set in: a split of a small terminal. Under them its words
/// break inside.
const NARROWEST: usize = 36;

/// When a page is read and in how many columns.
#[derive(Debug, Clone, Copy)]
pub struct Reading {
    /// A run that waits for a moment says how long is left.
    now: Timestamp,
    /// What a drawing has at most.
    columns: usize,
}

impl Reading {
    /// A page read at `now`, with room for a whole drawing.
    #[must_use]
    pub const fn at(now: Timestamp) -> Self {
        Self {
            now,
            columns: DRAWING,
        }
    }

    /// The same page in a terminal of so many columns.
    #[must_use]
    pub fn in_columns(self, columns: usize) -> Self {
        Self {
            columns: columns.clamp(NARROWEST, DRAWING),
            ..self
        }
    }
}

/// Who reads a card, which is what a page of it depends on beside the card.
pub struct Reader<'a> {
    pub reading: Reading,
    /// Whether they can write on a part of the plan, so each one shows its address.
    pub writes: bool,
    /// What else there is on a part: what a review found, what somebody noted.
    pub beside: &'a dyn Fn(&Part) -> Vec<Block>,
}

impl Reader<'_> {
    /// Somebody who reads the plan and nothing on it.
    #[must_use]
    pub fn only_reads(reading: Reading) -> Self {
        Reader {
            reading,
            writes: false,
            beside: &|_| Vec::new(),
        }
    }
}

/// A card under its title. A round that another one replaced is the title alone.
#[must_use]
pub fn section_of(card: &PlanCard, reader: &Reader<'_>) -> Block {
    let page = Page { card, reader };
    let mut title = Words::new().heading(&card.title);
    if let Some(says) = &card.says {
        title = title.dot().heading(says);
    }
    Block::Section {
        level: Some(HeadingLevel::H2),
        title: title.done(),
        subtitle: None,
        children: card.blocks.iter().flat_map(|it| page.block(it)).collect(),
    }
}

/// The styles a text of a plan can have.
fn plain() -> TextRun {
    TextRun::plain("")
}

fn strong() -> TextRun {
    plain().tone(Tone::Strong).strong()
}

fn quiet() -> TextRun {
    plain().tone(Tone::Muted)
}

/// A line in the making.
#[derive(Default)]
pub(super) struct Words(Vec<TextRun>);

impl Words {
    pub(super) const fn new() -> Self {
        Self(Vec::new())
    }

    fn like(mut self, style: &TextRun, text: &str) -> Self {
        let opens = self.0.is_empty();
        self.0.extend(said_like(style, text, opens));
        self
    }

    pub(super) fn plain(self, text: &str) -> Self {
        self.like(&plain(), text)
    }

    /// Words that open a line of their own under other lines.
    fn opening(mut self, text: &str) -> Self {
        self.0.extend(said_like(&plain(), text, true));
        self
    }

    pub(super) fn strong(self, text: &str) -> Self {
        self.like(&strong(), text)
    }

    pub(super) fn quiet(self, text: &str) -> Self {
        self.like(&quiet(), text)
    }

    /// The words of a title, which is strong by itself. Its number is no list: nothing but words
    /// can go on after the marks of a heading.
    pub(super) fn heading(mut self, text: &str) -> Self {
        let style = plain().tone(Tone::Strong);
        self.0.extend(said_like(&style, text, false));
        self
    }

    pub(super) fn code(mut self, text: impl Into<String>) -> Self {
        self.0.push(TextRun::plain(text).code());
        self
    }

    /// Characters that are this module's own, in a tone.
    fn sign(mut self, tone: Tone, text: &str) -> Self {
        self.0.push(TextRun::plain(text).tone(tone));
        self
    }

    /// What goes on in a line of its own.
    fn under(mut self) -> Self {
        self.0.push(TextRun::plain("\n"));
        self
    }

    /// What parts one thing of a line from the next. Nothing opens with it.
    pub(super) fn dot(self) -> Self {
        if self.0.is_empty() {
            return self;
        }
        self.sign(Tone::Muted, " · ")
    }

    /// A stop after `text` when it has none, and a space.
    pub(super) fn stop(self, text: &str) -> Self {
        let stop = if is_a_sentence(text) { " " } else { ". " };
        self.sign(Tone::Default, stop)
    }

    /// `· step 1`, `· steps 2, 3 and 4`.
    pub(super) fn steps(self, steps: &[StepRef]) -> Self {
        let numbers: Vec<String> = steps.iter().map(|it| it.number.to_string()).collect();
        match numbers.len() {
            0 => self,
            1 => self.dot().quiet(&format!("step {}", listed(&numbers))),
            _ => self.dot().quiet(&format!("steps {}", listed(&numbers))),
        }
    }

    fn changed(self, changed: bool) -> Self {
        if changed {
            self.dot().sign(Tone::Accent, sign::CHANGED)
        } else {
            self
        }
    }

    /// How serious a finding is.
    pub(super) fn sign_of(self, severity: FindingSeverity, text: &str) -> Self {
        let tone = match severity {
            FindingSeverity::Note | FindingSeverity::Minor => Tone::Muted,
            FindingSeverity::Major | FindingSeverity::Blocking => Tone::Warning,
        };
        self.sign(tone, text)
    }

    /// The same with no space at its end.
    pub(super) fn trimmed(mut self) -> Self {
        if let Some(last) = self.0.last_mut() {
            last.text.truncate(last.text.trim_end().len());
        }
        self
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn done(self) -> RichText {
        RichText { runs: self.0 }
    }

    pub(super) fn paragraph(self) -> Block {
        Block::paragraph(self.done())
    }

    pub(super) fn item(self) -> ListItem {
        ListItem::new(self.done())
    }
}

pub(super) fn list(items: impl IntoIterator<Item = ListItem>) -> Block {
    Block::List {
        ordered: false,
        items: items.into_iter().collect(),
    }
}

/// A column of sentences. A terminal breaks them in lines where another column is cut.
pub(super) fn sentences(title: &str) -> TableColumn {
    TableColumn::new(said_flat(title)).width(ColumnWidth::Grow(1))
}

pub(super) fn subsection(title: Words, children: Vec<Block>) -> Block {
    Block::Section {
        level: Some(HeadingLevel::H3),
        title: title.done(),
        subtitle: None,
        children,
    }
}

/// The lines of a drawing, in code so their columns stay in line.
fn drawn(lines: Vec<Runs>) -> Block {
    let run = |run: drawing::Run| {
        let style = match run.ink {
            Ink::Plain => plain(),
            Ink::Strong => strong(),
            Ink::Quiet | Ink::Faint => quiet(),
            Ink::Plan | Ink::Number => plain().tone(Tone::Accent),
            Ink::Working => plain().tone(Tone::Info),
            Ink::You => plain().tone(Tone::Warning),
            Ink::Worse => plain().tone(Tone::Danger),
            Ink::Free => plain().tone(Tone::Success),
            Ink::Gone => quiet().strikethrough(),
        };
        TextRun {
            text: run.text,
            ..style
        }
    };
    let lines = lines.into_iter().map(|line| {
        CodeLine::new(RichText {
            runs: line.into_iter().map(run).collect(),
        })
    });
    Block::CodeBlock {
        title: None,
        caption: None,
        language: None,
        lines: lines.collect(),
    }
}

/// What it says now, with what it said the round before struck through in front.
fn worded(line: Words, worded: &Worded) -> Words {
    let line = match &worded.was {
        Some(was) => line
            .like(&quiet().strikethrough(), was)
            .sign(Tone::Muted, " → "),
        None => line,
    };
    line.strong(&worded.text)
}

struct Page<'a> {
    card: &'a PlanCard,
    reader: &'a Reader<'a>,
}

impl Page<'_> {
    /// `line` with the address of `place` at its end, for who can write on it.
    fn at(&self, line: Words, place: &impl Display) -> Words {
        if self.reader.writes {
            line.dot().code(place.to_string())
        } else {
            line
        }
    }

    fn beside(&self, part: &Part) -> Vec<Block> {
        (self.reader.beside)(part)
    }

    /// What there is on the part the rows of a block are items of.
    fn beside_rows<'r>(&self, mut places: impl Iterator<Item = &'r PlanPlace>) -> Vec<Block> {
        let first = places.next();
        first.map_or_else(Vec::new, |place| self.beside(&place.part))
    }

    fn block(&self, block: &PlanBlock) -> Vec<Block> {
        let mut heading = Words::new();
        if let Some(says) = &block.heading {
            heading = heading.heading(says);
        }
        let children = match &block.body {
            PlanBlockBody::Since { rows } => since(rows),
            PlanBlockBody::Differs { rows } => vec![list(rows.iter().map(differs))],
            PlanBlockBody::Claim {
                text,
                before,
                place,
            } => {
                let mut says = vec![self.at(Words::new().strong(text), place).paragraph()];
                says.extend(before.iter().map(|it| Words::new().quiet(it).paragraph()));
                says.extend(self.beside(&Part::Plan));
                says.extend(self.beside(&place.part));
                says
            }
            PlanBlockBody::Why { text, from, place } => self.why(text, from, place),
            PlanBlockBody::Steps(steps) => self.steps(steps),
            PlanBlockBody::Picture {
                note,
                numbers,
                place,
                painted,
            } => {
                heading = self.at(heading, place);
                let mut says = self.picture(painted, numbers.as_deref());
                says.extend(note.iter().map(|it| Words::new().quiet(it).paragraph()));
                says.extend(self.beside(&place.part));
                says
            }
            PlanBlockBody::Facts { facts } => vec![Block::KeyValue {
                rows: facts.iter().map(fact).collect(),
            }],
            PlanBlockBody::First { rows } => return self.first(block.heading.as_deref(), rows),
            PlanBlockBody::Outcomes { heads, rows, note } => {
                let columns = heads.iter().map(|head| sentences(head)).collect();
                let table = table_block(columns, rows.iter().map(|it| self.outcome(it)).collect());
                let mut says = vec![table];
                says.extend(note.iter().map(|it| Words::new().quiet(it).paragraph()));
                says.extend(self.beside_rows(rows.iter().map(|it| &it.place)));
                says
            }
            PlanBlockBody::How {
                text,
                parts,
                follow,
                changed,
                place,
            } => {
                heading = self.at(heading.changed(*changed), place);
                let mut says: Vec<Block> = text.iter().flat_map(|it| paragraphs(it)).collect();
                let columns = self.reader.reading.columns;
                says.extend(parts.iter().flat_map(|it| titled_parts(it, columns)));
                says.extend(follow.iter().flat_map(followed));
                says.extend(self.beside(&place.part));
                says
            }
            PlanBlockBody::Money(money) => {
                heading = self.at(heading, &money.place);
                self.money(money)
            }
            PlanBlockBody::Choices { rows } => {
                let mut says: Vec<Block> = rows.iter().flat_map(|it| self.choice(it)).collect();
                says.extend(self.beside(&Part::Choices));
                says
            }
            PlanBlockBody::Risks { heads, rows } => {
                let columns = heads.iter().map(|head| sentences(head)).collect();
                let table = table_block(columns, rows.iter().map(|it| self.risk(it)).collect());
                let mut says = vec![table];
                says.extend(self.beside_rows(rows.iter().map(|it| &it.place)));
                says
            }
            PlanBlockBody::Limits { groups } => {
                groups.iter().flat_map(|it| self.limits(it)).collect()
            }
            PlanBlockBody::Nothing { text } => vec![Words::new().quiet(text).paragraph()],
            // How many it read is what a person presses to see them. A text has them further down,
            // and the number alone tells nothing.
            PlanBlockBody::Source { missed, .. } => {
                let missed = missed.iter().map(|missed| {
                    let line = Words::new().like(&plain().tone(Tone::Warning), missed);
                    line.stop(missed).trimmed().paragraph()
                });
                missed.collect()
            }
        };
        if heading.is_empty() {
            return children;
        }
        vec![subsection(heading, children)]
    }

    fn why(&self, text: &str, from: &[String], place: &PlanPlace) -> Vec<Block> {
        let mut says = paragraphs(text);
        let from = from
            .iter()
            .fold(Words::new(), |line, from| line.dot().plain(from));
        let from = self.at(from, place);
        if !from.is_empty() {
            says.push(from.paragraph());
        }
        says.extend(self.beside(&place.part));
        says
    }

    fn picture(&self, painted: &Painted, numbers: Option<&str>) -> Vec<Block> {
        let columns = self.reader.reading.columns;
        let mut lines = match painted {
            Painted::Calendar(steps) => return self.steps(steps),
            // It has no lines: a reader without the drawing gets the sentence that tells it.
            Painted::Image { says, .. } => return paragraphs(says),
            _ => drawing::painted(painted, columns),
        };
        if let Some(numbers) = numbers.filter(|_| drawing::has_bare_numbers(painted, columns)) {
            lines.push(Runs::new());
            lines.push(vec![
                drawing::Run {
                    text: "1".to_owned(),
                    ink: Ink::Number,
                },
                drawing::Run {
                    text: format!("  {numbers}"),
                    ink: Ink::Quiet,
                },
            ]);
        }
        vec![drawn(lines)]
    }

    /// Where a link goes, for who has nothing to press: `See step 7.`, `See the other two ways
    /// under “Choices made for you”.`
    fn leads(&self, link: &PlanLink) -> Option<String> {
        let PlanTarget::Block { block, place } = &link.to else {
            return None;
        };
        // The number finds a step wherever it is.
        if (place.iter()).any(|place| matches!(place.part, Part::Step { .. })) {
            return Some(format!("{}.", link.label));
        }
        let block = self.card.blocks.iter().find(|it| it.id == *block)?;
        let heading = block.heading.as_ref()?;
        Some(format!("{} under “{heading}”.", link.label))
    }

    fn first(&self, heading: Option<&str>, rows: &[FirstRow]) -> Vec<Block> {
        let items = rows.iter().map(|row| {
            let line = Words::new().strong(&row.what).stop(&row.what);
            let mut line = line.plain(&row.why);
            if let Some(leads) = row.links.iter().find_map(|it| self.leads(it)) {
                line = line.stop(&row.why).plain(&leads);
            }
            let line = line.changed(row.changed);
            match row.place.part {
                // Its own row shows the address of a step.
                Part::Step { .. } => line.item(),
                _ => self.at(line, &row.place).item(),
            }
        });
        let callout = Block::Callout {
            tone: Tone::Warning,
            icon: Some(IconKind::Warning),
            title: heading.map(said),
            body: vec![list(items)],
        };
        let mut says = vec![callout];
        says.extend(self.beside_rows(rows.iter().map(|it| &it.place)));
        says
    }

    fn outcome(&self, row: &OutcomeRow) -> TableRow {
        let sign = |line: Words| match row.stands {
            OutcomeStands::Holds => line.sign(Tone::Success, "✓ "),
            OutcomeStands::Fails => line.sign(Tone::Danger, "✕ "),
            OutcomeStands::Open | OutcomeStands::Dropped => line,
        };
        let what = Words::new().plain(&row.what).under();
        let what = sign(what).quiet(&row.checked);
        let after = match row.stands {
            OutcomeStands::Dropped => Words::new()
                .like(&quiet().strikethrough(), &row.after.text)
                .sign(Tone::Warning, " (did not happen)"),
            _ => worded(Words::new(), &row.after),
        };
        let after = match row.worse {
            true => after.sign(Tone::Warning, &format!(" ({})", sign::WORSE)),
            false => after,
        };
        TableRow::new(vec![
            self.at(what, &row.place).done(),
            said(&row.today),
            after.changed(row.after.changed).done(),
        ])
    }

    fn money(&self, money: &MoneyView) -> Vec<Block> {
        let mut says = vec![
            Words::new().plain(&money.title).paragraph(),
            drawn(drawing::money(money, self.reader.reading.columns)),
        ];
        says.extend(
            money
                .note
                .iter()
                .map(|it| Words::new().quiet(it).paragraph()),
        );
        says.extend(self.beside(&money.place.part));
        says
    }

    fn choice(&self, choice: &ChoiceView) -> Vec<Block> {
        let question = Words::new().strong(&choice.question).steps(&choice.steps);
        let question = self.at(question.changed(choice.changed), &choice.place);
        let mut says = vec![question.paragraph()];
        says.push(if choice.compared_on.is_empty() {
            list(choice.options.iter().map(|it| option(it).item()))
        } else {
            let heads = choice.compared_on.iter().map(|head| sentences(head));
            let rows = choice.options.iter().map(|it| {
                let values = it.values.iter().map(|value| match it.picked {
                    true => Words::new().strong(value).done(),
                    false => said(value),
                });
                TableRow::new([option(it).done()].into_iter().chain(values).collect())
            });
            table_block(
                [sentences("")].into_iter().chain(heads).collect(),
                rows.collect(),
            )
        });
        says.extend(self.beside(&choice.place.part));
        says
    }

    fn risk(&self, row: &RiskRow) -> TableRow {
        let what = Words::new().plain(&row.what).steps(&row.steps);
        TableRow::new(vec![
            self.at(what.changed(row.changed), &row.place).done(),
            said(&row.shows),
            said(&row.then),
        ])
    }

    fn limits(&self, group: &LimitGroup) -> Vec<Block> {
        let name = Words::new().like(&plain().tone(Tone::Strong), &group.name);
        let mut says = vec![name.paragraph()];
        says.push(list(group.rows.iter().map(|it| self.limit(it).item())));
        says.extend(self.beside_rows(group.rows.iter().map(|it| &it.place)));
        says
    }

    fn limit(&self, row: &LimitRow) -> Words {
        let mut line = Words::new();
        if let Some(what) = &row.what {
            line = line.strong(what).stop(what);
        }
        if row.unprotected {
            line = line.sign(Tone::Warning, &format!("({}) ", sign::UNPROTECTED));
        }
        let line = line.plain(&row.says).steps(row.step.as_slice());
        self.at(line.changed(row.changed), &row.place)
    }

    // The steps.

    /// The steps as a list with the numbers they have, what a person does between them where it
    /// happens, and then when each thing happens.
    fn steps(&self, steps: &StepsView) -> Vec<Block> {
        let mut says = Vec::new();
        let mut run = Words::new();
        for row in &steps.rows {
            if let StepRow::Step(step) = row {
                if !run.is_empty() {
                    run = run.under();
                }
                run = self.step(run, step);
                continue;
            }
            let before = std::mem::take(&mut run);
            says.extend((!before.is_empty()).then(|| before.paragraph()));
            says.push(self.between(row).paragraph());
        }
        says.extend((!run.is_empty()).then(|| run.paragraph()));
        let lanes = drawing::timeline(steps, self.reader.reading.columns);
        if !lanes.is_empty() {
            says.push(drawn(lanes));
        }
        says
    }

    /// `1. Cap the wait at 30 seconds · src/retry.rs · 12 min · after 2`, then a line for each
    /// thing it did beside the plan. When it happens goes first: at the end, `4 min to spare · 4
    /// min` reads as one thing said twice.
    ///
    /// The number is written and not left to a list, because the list of what a person reads goes
    /// on over a phase, a question or a step nobody built, and a list of Markdown starts again.
    fn step(&self, line: Words, step: &StepLine) -> Words {
        let number = format!("{}. ", step.step.number);
        let line = line.sign(Tone::Accent, &number);
        let line = match step.state {
            PlanStepState::Done => line.sign(Tone::Success, "✓ "),
            _ => line,
        };
        let mut line = worded(line, &step.title).changed(step.title.changed);
        for (at, file) in step.files.iter().enumerate() {
            line = if at == 0 {
                line.dot()
            } else {
                line.quiet(", ")
            }
            .code(file);
        }
        for says in step.when.iter().chain(&step.says) {
            line = line.dot().like(&look(step.state), says);
        }
        line = self.at(line, &step.place);
        for also in &step.also {
            line = line
                .under()
                .sign(Tone::Default, &format!("{}- ", " ".repeat(number.len())))
                .opening(also);
        }
        line
    }

    /// What stands between two steps.
    fn between(&self, row: &StepRow) -> Words {
        match row {
            StepRow::Step(step) => self.step(Words::new(), step),
            StepRow::Phase { name } => Words::new().strong(name),
            StepRow::Person {
                who,
                what,
                when,
                until,
                past,
                ..
            } => {
                let line = match past {
                    true => Words::new().sign(Tone::Success, "✓ "),
                    false => Words::new().sign(Tone::Warning, &format!("{} ", drawing::YOU)),
                };
                let mut line = line.strong(who).plain(&format!(" {what}"));
                if let Some(when) = when {
                    line = line.dot().quiet(when);
                }
                match until.filter(|_| !past) {
                    Some(until) => line
                        .dot()
                        .sign(Tone::Warning, &due(until, self.reader.reading.now)),
                    None => line,
                }
            }
            StepRow::After { says, .. } => Words::new().quiet("· ").quiet(says),
            // Alone between two steps, its words need no sign to be explained.
            StepRow::Line { says, undo } => {
                let tone = match undo {
                    UndoLook::Free => Tone::Success,
                    UndoLook::Until => Tone::Warning,
                    UndoLook::Never => Tone::Danger,
                };
                Words::new().like(&plain().tone(tone).strong(), says)
            }
        }
    }
}

/// How what is said of a step looks.
fn look(state: PlanStepState) -> TextRun {
    let tone = match state {
        PlanStepState::Working => Tone::Info,
        PlanStepState::NeedsYou => Tone::Warning,
        PlanStepState::Failed => Tone::Danger,
        PlanStepState::Proposed
        | PlanStepState::Waiting
        | PlanStepState::Done
        | PlanStepState::Stopped
        | PlanStepState::LeftOut => Tone::Muted,
    };
    plain().tone(tone)
}

/// A text in its paragraphs.
pub(super) fn paragraphs(text: &str) -> Vec<Block> {
    let paragraphs = text.split("\n\n").map(str::trim);
    paragraphs
        .filter(|paragraph| !paragraph.is_empty())
        .map(|paragraph| Words::new().plain(paragraph).paragraph())
        .collect()
}

fn since(rows: &[SinceRow]) -> Vec<Block> {
    let rows = rows
        .iter()
        .map(|row| KeyValueRow::new(said_flat(&row.what), said(&row.says)));
    vec![Block::KeyValue {
        rows: rows.collect(),
    }]
}

fn differs(row: &DiffersRow) -> ListItem {
    let line = Words::new().strong(&row.what).stop(&row.what);
    line.plain(&row.why).trimmed().item()
}

fn fact(fact: &PlanFact) -> KeyValueRow {
    let mut line = Words::new().strong(&fact.value);
    if let Some(small) = &fact.small {
        line = line.quiet(&format!(" ({small})"));
    }
    KeyValueRow::new(said_flat(&fact.name), line.changed(fact.changed).done())
}

fn titled_parts(parts: &TitledParts, columns: usize) -> Vec<Block> {
    vec![
        Words::new().strong(&parts.title).paragraph(),
        drawn(drawing::pieces(&parts.parts, columns)),
    ]
}

fn followed(follow: &FollowView) -> Vec<Block> {
    let rows = follow.rows.iter().map(|row| {
        let says = Words::new().plain(&row.what).steps(&row.steps);
        KeyValueRow::new(said_flat(&row.at), says.done())
    });
    vec![
        Words::new().strong(&follow.title).paragraph(),
        Block::KeyValue {
            rows: rows.collect(),
        },
    ]
}

/// `● One constant in the code. Every retry goes through it.`
fn option(option: &OptionView) -> Words {
    let (sign, tone) = match option.picked {
        true => ("● ", Tone::Accent),
        false => ("○ ", Tone::Muted),
    };
    let line = Words::new().sign(tone, sign);
    let line = match option.picked {
        true => line.strong(&option.name),
        false => line.plain(&option.name),
    };
    if option.says.is_empty() {
        return line;
    }
    line.stop(&option.name).plain(&option.says)
}
