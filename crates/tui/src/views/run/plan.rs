//! The card of a plan in the thread: every block the daemon gives, in its order and its words, set
//! in the cells there are.
//!
//! [`paint`] loops over the blocks and gives each part its columns, its ink and what a key does on
//! it. Which words show, in which order and with which numbers comes in the card, and so does where
//! every mark of a drawing falls.
//!
//! From [`WIDE`] cells on, what a person compares stands side by side. Under them it goes one
//! thing after another, and what a line says of itself stays with it.
//!
//! Each block is a [`Piece`] for its heading and one for each of its rows, under names that hold
//! while the plan is built, so the row a person reads stays where it was when another one changes.
//!
//! To paint a new kind of block, add it to `Card::block`, and what a note on it quotes to
//! `words_at` in the state of the window.

mod steps;
pub(super) mod words;

use std::collections::BTreeMap;

use ratatui::style::{Modifier, Style};
use surco_tokens::Tone;
use yunta_domain::id::TaskId;
use yunta_domain::plan::card::{
    ChoiceView, DiffersRow, FirstRow, FollowView, LimitGroup, LimitRow, MoneyView, OptionView,
    OutcomeRow, OutcomeStands, Painted, PlanBlock, PlanBlockBody, PlanCard, PlanEvidence, PlanFact,
    PlanLink, PlanTarget, RiskRow, SinceRow, StepRef, TitledParts, UndoLook, Worded,
};
use yunta_domain::plan::PlanPlace;
use yunta_render::plan::card::sign;
use yunta_render::plan::drawing::{self, Runs, WIDE};
use yunta_render::run_window::evidence::steps_of;

use self::words::{beside, indented, rows, Lines, Words, APART};
use super::pen::{Pen, RowInk};
use crate::geometry::display_width;
use crate::state::run::laid::{Piece, PieceId, Row, Stop};
use crate::state::run::plan::{indexed, CardNow};
use crate::theme::TuiTheme;

/// The cells what goes under a line starts at.
const UNDER: usize = 2;

/// The room between two columns.
const GAP: usize = 2;

/// The label of a row takes at most one part in so many of the width: what it says needs the rest.
const LABEL_PART: usize = 3;

/// The sign and the tone of whether there is a way back.
pub(super) const fn undo_sign(theme: &TuiTheme, undo: UndoLook) -> (&'static str, Tone) {
    match undo {
        UndoLook::Free => (theme.undo_glyph(), Tone::Success),
        UndoLook::Until => (theme.undo_glyph(), Tone::Warning),
        UndoLook::Never => (theme.final_glyph(), Tone::Danger),
    }
}

/// The card of `entry` as it stands `now`.
pub(super) fn paint(pen: Pen<'_>, entry: &str, card: &PlanCard, now: &CardNow) -> Vec<Piece> {
    let mut painter = Card {
        pen,
        entry,
        card,
        now,
        steps: steps_of(card)
            .map(|line| (line.step.number, line.step.id.clone()))
            .collect(),
        block: "",
        links: Links::default(),
        pieces: Vec::new(),
    };
    painter.head();
    if !now.folded {
        painter.index();
        let mut before = None;
        for block in &card.blocks {
            painter.block(before.replace(block), block);
        }
    }
    painter.pieces
}

struct Card<'a> {
    pen: Pen<'a>,
    entry: &'a str,
    card: &'a PlanCard,
    now: &'a CardNow,
    /// The step each number of a drawing names.
    steps: BTreeMap<u32, TaskId>,
    /// The block that is painted.
    block: &'a str,
    links: Links,
    pieces: Vec<Piece>,
}

/// Where the links painted so far in a block lead. Two that lead to one place are two things to
/// press.
#[derive(Default)]
struct Links(Vec<PlanTarget>);

impl Links {
    fn next(&mut self, entry: &str, block: &str, to: PlanTarget) -> Stop {
        let nth = self.0.iter().filter(|held| **held == to).count();
        self.0.push(to.clone());
        Stop::PlanLink {
            entry: entry.to_string(),
            block: block.to_string(),
            to,
            nth,
        }
    }
}

impl<'a> Card<'a> {
    fn words(&self) -> Words<'a> {
        Words::new(self.pen.theme)
    }

    const fn cells(&self) -> usize {
        self.pen.cells
    }

    const fn is_wide(&self) -> bool {
        self.pen.cells >= WIDE
    }

    /// Words in a tone that stand out also where there is no color.
    fn bold(&self, tone: Tone) -> Style {
        self.pen.theme.tone(tone).add_modifier(Modifier::BOLD)
    }

    // Its title and its index.

    /// The title, and what the card says beside it. A round that another one replaced is this line
    /// alone until somebody opens it.
    fn head(&mut self) {
        let theme = self.pen.theme;
        let clean = |text: &str| self.pen.clean(text);
        let (title, says) = (
            clean(&self.card.title),
            self.card.says.as_deref().map(clean),
        );
        let row = self.pen.row();
        let head = if self.card.replaced_by.is_none() {
            let row = row.say(title, theme.primary());
            match says {
                Some(says) => row.say(APART, theme.muted()).say(says, theme.muted()),
                None => row,
            }
        } else {
            let style = if self.now.folded {
                theme.muted()
            } else {
                theme.primary()
            };
            let row = row.stop(Stop::PlanRound(self.entry.to_string()), title, style);
            match says {
                Some(says) => row
                    .say(format!(" {} ", theme.sep()), theme.muted())
                    .say(says, theme.muted()),
                None => row,
            }
        };
        let sign = match (self.card.replaced_by, self.now.folded) {
            (None, _) => self.pen.row(),
            (Some(_), true) => self.pen.row().say(theme.opens_glyph(), theme.muted()),
            (Some(_), false) => self.pen.row().say(theme.closes_glyph(), theme.muted()),
        };
        let id = PieceId::Entry(self.entry.to_string());
        let row = self.pen.between(head, sign);
        self.pieces.push(Piece::new(id, vec![row]).counted());
    }

    /// The names of its parts, in as many rows as they take. The one that is read is marked when
    /// the window is painted, for a scroll to paint nothing of the card again.
    fn index(&mut self) {
        let mut painted: Vec<Row> = Vec::new();
        let mut row = RowInk::default();
        for (block, name) in indexed(self.card) {
            let name = self.pen.clean(name);
            let cells = display_width(&name);
            if row.used > 0 && row.used + APART.len() + cells > self.cells() {
                painted.push(self.pen.end(std::mem::take(&mut row)));
            }
            let stop = Stop::PlanPart {
                entry: self.entry.to_string(),
                block: block.to_string(),
            };
            let gap = if row.used == 0 { 0 } else { APART.len() };
            row = row.gap(gap).stop(stop, name, self.pen.theme.muted());
        }
        if row.used > 0 {
            painted.push(self.pen.end(row));
        }
        if !painted.is_empty() {
            let id = PieceId::part(self.entry, "index");
            self.pieces.push(Piece::new(id, painted));
        }
    }

    // Its blocks.

    fn block(&mut self, before: Option<&PlanBlock>, block: &'a PlanBlock) {
        self.block = &block.id;
        self.links = Links::default();
        let first = self.pieces.len();
        let heading = block.heading.as_deref();
        match &block.body {
            PlanBlockBody::Since { rows } => self.since(heading, rows),
            PlanBlockBody::Differs { rows } => self.differs(heading, rows),
            PlanBlockBody::Claim {
                text,
                before,
                place,
            } => {
                let says = self.at(place).strong(text);
                let mut lines = says.wrapped(self.cells());
                lines.extend(self.under(before.as_deref()));
                self.push("", self.headed(heading, lines));
            }
            PlanBlockBody::Why { text, from, place } => {
                let mut lines = self.at(place).plain(text).wrapped(self.cells());
                // Names of where it comes from, all as quiet as each other.
                let from = from.iter().map(|it| it.replace('`', ""));
                let from = from.fold(self.words(), |line, it| line.dot().quiet(&it));
                lines.extend(from.wrapped(self.cells()));
                self.push("", self.headed(heading, lines));
            }
            PlanBlockBody::Steps(view) => {
                self.push("", self.headed(heading, Lines::new()));
                self.steps(view, false);
            }
            PlanBlockBody::Picture {
                note,
                numbers,
                place,
                painted,
            } => self.picture(heading, painted, numbers.as_deref(), note.as_deref(), place),
            PlanBlockBody::Facts { facts } => {
                let facts = self.facts(facts);
                self.push("", self.headed(heading, facts));
            }
            PlanBlockBody::First { rows } => self.first(heading, rows),
            PlanBlockBody::Outcomes { heads, rows, note } => {
                self.outcomes(heading, heads, rows, note.as_deref());
            }
            PlanBlockBody::How {
                text,
                parts,
                follow,
                changed,
                place,
            } => {
                let text = text.as_deref();
                self.how(heading, text, *changed, place);
                self.parts(parts.as_ref(), text.is_some());
                self.follow(follow.as_ref(), text.is_some() || parts.is_some());
            }
            PlanBlockBody::Money(money) => self.money(heading, money),
            PlanBlockBody::Choices { rows } => {
                self.push("", self.headed(heading, Lines::new()));
                for (at, row) in rows.iter().enumerate() {
                    let mut lines = if at > 0 { vec![Vec::new()] } else { Vec::new() };
                    lines.extend(self.choice(row));
                    self.push(row.place.to_string(), lines);
                }
            }
            PlanBlockBody::Risks { heads, rows } => self.risks(heading, heads, rows),
            PlanBlockBody::Limits { groups } => self.limits(heading, groups),
            PlanBlockBody::Nothing { text } => {
                let says = self.words().quiet(text).wrapped(self.cells());
                self.push("", self.headed(heading, says));
            }
            PlanBlockBody::Source { says, missed, link } => {
                let mut line = self.words().quiet(says);
                if let Some(missed) = missed {
                    line = line.quiet(". ").like(self.bold(Tone::Warning), missed);
                }
                let line = self.linked(line, link);
                self.push("", self.headed(heading, line.wrapped(self.cells())));
            }
        }
        // An empty row before the first one with something to say. Why the plan is there goes on
        // from what it claims.
        let goes_on = block.heading.is_none()
            && matches!(block.body, PlanBlockBody::Why { .. })
            && before.is_some_and(|it| matches!(it.body, PlanBlockBody::Claim { .. }));
        if let Some(piece) = self.pieces.get_mut(first).filter(|_| !goes_on) {
            piece.rows.insert(0, Row::default());
        }
    }

    /// Adds `lines` as the rows of the block that `row` names. Nothing to say takes no row.
    fn push(&mut self, row: impl Into<String>, lines: Lines) {
        if lines.is_empty() {
            return;
        }
        let id = PieceId::Block {
            entry: self.entry.to_string(),
            block: self.block.to_string(),
            row: row.into(),
        };
        self.pieces.push(Piece::new(id, rows(lines)));
    }

    /// `lines` under the heading of the block.
    fn headed(&self, heading: Option<&str>, lines: Lines) -> Lines {
        let heading = heading.map(|says| self.words().strong(says));
        let heading = heading.map(|says| says.wrapped(self.cells()));
        heading.into_iter().flatten().chain(lines).collect()
    }

    /// A quiet line under others.
    fn under(&self, says: Option<&str>) -> Lines {
        let says = says.map(|says| self.words().quiet(says).wrapped(self.cells()));
        says.unwrap_or_default()
    }

    /// Words a person can write on: they are the ones a note there quotes.
    fn at(&self, place: &PlanPlace) -> Words<'a> {
        self.at_nth(place, 0)
    }

    /// The `nth` thing the block says of `place`, which is one more to press.
    fn at_nth(&self, place: &PlanPlace, nth: usize) -> Words<'a> {
        self.words().on(Stop::PlanPlace {
            entry: self.entry.to_string(),
            block: self.block.to_string(),
            place: place.clone(),
            nth,
        })
    }

    fn link(&mut self, to: PlanTarget) -> Stop {
        self.links.next(self.entry, self.block, to)
    }

    fn evidence(&mut self, evidence: &PlanEvidence) -> Stop {
        let evidence = evidence.clone();
        self.link(PlanTarget::Evidence { evidence })
    }

    /// `line`, then `link` after it. A link that leaves a note says so once it did, and is not
    /// there where nobody takes a note.
    fn linked(&mut self, line: Words<'a>, link: &PlanLink) -> Words<'a> {
        let label = match &link.to {
            PlanTarget::Note { .. } => match self.now.note(&link.to) {
                None => return line,
                Some(on) => on.says(&link.label),
            },
            _ => link.label.as_str(),
        };
        let stop = self.link(link.to.clone());
        let label = label.replace(' ', "\u{a0}");
        line.apart()
            .on(stop)
            .like(self.pen.theme.link(), &label)
            .off()
    }

    /// `line` with the runs of a drawing, where the number of a step opens it.
    fn drawn(&mut self, line: Words<'a>, runs: &Runs) -> Words<'a> {
        line.drawn(runs, |number| {
            let step = self.steps.get(&number)?.clone();
            let evidence = PlanEvidence::Step { step };
            let to = PlanTarget::Evidence { evidence };
            Some(self.links.next(self.entry, self.block, to))
        })
    }

    fn drawing(&mut self, drawing: &[Runs]) -> Lines {
        let lines = drawing.iter().map(|runs| {
            let line = self.words();
            self.drawn(line, runs).line()
        });
        lines.collect()
    }

    /// `line`, then the steps it is about by their numbers.
    fn about(&mut self, line: Words<'a>, steps: &[StepRef]) -> Words<'a> {
        if steps.is_empty() {
            return line;
        }
        self.drawn(line.apart(), &drawing::naming(steps))
    }

    /// What it says now, after what it said the round before.
    fn worded(line: Words<'a>, worded: &Worded) -> Words<'a> {
        match &worded.was {
            Some(was) => line.gone(was).quiet(" → ").strong(&worded.text),
            None => line.strong(&worded.text),
        }
    }

    /// The cells of a column of labels: what the longest takes, while it leaves room for what goes
    /// beside it.
    fn label_cells<'l>(&self, labels: impl Iterator<Item = &'l str>) -> usize {
        let widest = labels.map(|label| display_width(&self.pen.clean(label)));
        let widest = widest.max().unwrap_or_default() + GAP;
        widest.min(self.cells() / LABEL_PART)
    }

    /// `lines` with a label at their left.
    fn labelled(label: &Words<'a>, column: usize, lines: Lines) -> Lines {
        let label = label.wrapped(column.saturating_sub(GAP));
        beside(vec![(label, column), (lines, 0)], 0)
    }

    fn since(&mut self, heading: Option<&str>, since: &[SinceRow]) {
        self.push("", self.headed(heading, Lines::new()));
        let column = self.label_cells(since.iter().map(|row| row.what.as_str()));
        for (at, row) in since.iter().enumerate() {
            let label = match &row.to {
                Some(to) => {
                    let stop = self.link(to.clone());
                    self.words().on(stop).like(self.pen.theme.link(), &row.what)
                }
                None => self.words().quiet(&row.what),
            };
            let says = self.words().plain(&row.says);
            let says = says.wrapped(self.cells().saturating_sub(column));
            self.push(format!("row {at}"), Self::labelled(&label, column, says));
        }
    }

    fn differs(&mut self, heading: Option<&str>, differs: &[DiffersRow]) {
        self.push("", self.headed(heading, Lines::new()));
        for (at, row) in differs.iter().enumerate() {
            // It names its step, and the link after it leads to what that step did.
            let mut lines = self.words().strong(&row.what).wrapped(self.cells());
            let why = self.words().plain(&row.why);
            let why = self.linked(why, &row.link);
            let why = why.wrapped(self.cells().saturating_sub(UNDER));
            lines.extend(indented(UNDER, why));
            self.push(format!("row {at}"), lines);
        }
    }

    fn picture(
        &mut self,
        heading: Option<&str>,
        painted: &Painted,
        numbers: Option<&str>,
        note: Option<&str>,
        place: &PlanPlace,
    ) {
        let cells = self.cells();
        let named = heading.map(|says| self.at(place).strong(says).wrapped(cells));
        self.push("", named.unwrap_or_default());
        if let Painted::Calendar(view) = painted {
            self.steps(view, true);
        } else {
            let mut lines = self.drawing(&drawing::painted(painted, cells));
            if let Some(numbers) = numbers.filter(|_| drawing::has_bare_numbers(painted, cells)) {
                let key = self.words().tone(Tone::Accent, "1").apart().quiet(numbers);
                lines.push(Vec::new());
                lines.extend(key.wrapped(cells));
            }
            self.push("drawing", lines);
        }
        self.push("note", self.under(note));
    }

    fn facts(&mut self, facts: &[PlanFact]) -> Lines {
        if self.is_wide() {
            let columns = facts.len().max(1);
            let width = self.cells().saturating_sub(GAP * (columns - 1)) / columns;
            let cells = facts.iter().map(|fact| {
                let name = self.words().quiet(&fact.name).changed(fact.changed);
                let mut lines = name.wrapped(width);
                lines.extend(self.value(fact).wrapped(width));
                if let Some(small) = &fact.small {
                    lines.extend(self.words().quiet(small).wrapped(width));
                }
                (lines, width)
            });
            return beside(cells.collect(), GAP);
        }
        let column = self.label_cells(facts.iter().map(|fact| fact.name.as_str()));
        let rows = facts.iter().flat_map(|fact| {
            let mut says = self.value(fact);
            if let Some(small) = &fact.small {
                says = says.apart().quiet(small);
            }
            let says = says.changed(fact.changed);
            let says = says.wrapped(self.cells().saturating_sub(column));
            Self::labelled(&self.words().quiet(&fact.name), column, says)
        });
        rows.collect()
    }

    fn value(&mut self, fact: &PlanFact) -> Words<'a> {
        let style = match fact.undo {
            Some(UndoLook::Until) => self.bold(Tone::Warning),
            Some(UndoLook::Never) => self.bold(Tone::Danger),
            Some(UndoLook::Free) | None => self.pen.theme.primary(),
        };
        let words = match &fact.evidence {
            Some(evidence) => self.words().on(self.evidence(evidence)),
            None => self.words(),
        };
        words.like(style, &fact.value).off()
    }

    fn first(&mut self, heading: Option<&str>, first: &[FirstRow]) {
        let theme = self.pen.theme;
        if let Some(heading) = heading {
            let style = self.bold(Tone::Warning);
            let sign = format!("{} ", theme.node_glyph("waiting"));
            let says = self.words().like(style, &sign).like(style, heading);
            self.push("", says.wrapped(self.cells()));
        }
        let cells = self.cells().saturating_sub(UNDER);
        for (at, row) in first.iter().enumerate() {
            let before = first.iter().take(at);
            let nth = before.filter(|held| held.place == row.place).count();
            let what = self.at_nth(&row.place, nth).strong(&row.what).off();
            let mut lines = what.changed(row.changed).wrapped(cells);
            let mut why = self.words().plain(&row.why);
            for link in &row.links {
                why = self.linked(why, link);
            }
            lines.extend(why.wrapped(cells));
            let name = match nth {
                0 => row.place.to_string(),
                _ => format!("{} {nth}", row.place),
            };
            self.push(name, indented(UNDER, lines));
        }
    }

    // What changes.

    fn outcomes(
        &mut self,
        heading: Option<&str>,
        heads: &[String],
        rows: &[OutcomeRow],
        note: Option<&str>,
    ) {
        let whole = self.cells().saturating_sub(2 * GAP);
        // What changes says it in a sentence, and the other two in a few words.
        let (what, today) = (whole * 2 / 5, whole * 27 / 100);
        let widths = [what, today, whole.saturating_sub(what + today)];
        let named = if self.is_wide() {
            let cells = heads.iter().zip(widths);
            let cells = cells.map(|(head, width)| (self.words().quiet(head).wrapped(width), width));
            beside(cells.collect(), GAP)
        } else {
            Lines::new()
        };
        self.push("", self.headed(heading, named));
        for row in rows {
            let lines = if self.is_wide() {
                self.outcome_beside(row, widths)
            } else {
                self.outcome_under(row)
            };
            self.push(row.place.to_string(), lines);
        }
        self.push("note", self.under(note));
    }

    fn outcome_beside(&mut self, row: &OutcomeRow, widths: [usize; 3]) -> Lines {
        let [what, today, after] = widths;
        let mut says = self.what_changes(row).wrapped(what);
        let checked = self.checked(row).wrapped(what.saturating_sub(UNDER));
        says.extend(indented(UNDER, checked));
        let was = self.today(row).wrapped(today);
        let then = self.after(row).wrapped(after);
        beside(vec![(says, what), (was, today), (then, after)], GAP)
    }

    /// What it is today and what it becomes in one line, which reads as the change it is.
    fn outcome_under(&mut self, row: &OutcomeRow) -> Lines {
        let cells = self.cells().saturating_sub(UNDER);
        let mut lines = self.what_changes(row).wrapped(self.cells());
        let becomes = self.today(row).quiet("  →  ").then(self.after(row));
        lines.extend(indented(UNDER, becomes.wrapped(cells)));
        lines.extend(indented(UNDER, self.checked(row).wrapped(cells)));
        lines
    }

    fn what_changes(&self, row: &OutcomeRow) -> Words<'a> {
        self.at(&row.place).plain(&row.what)
    }

    fn today(&self, row: &OutcomeRow) -> Words<'a> {
        self.words().quiet(&row.today)
    }

    fn after(&self, row: &OutcomeRow) -> Words<'a> {
        if row.stands == OutcomeStands::Dropped {
            return self.words().gone(&row.after.text);
        }
        let line = Self::worded(self.words(), &row.after);
        let line = if row.worse {
            line.apart().tone(Tone::Warning, sign::WORSE)
        } else {
            line
        };
        line.changed(row.after.changed)
    }

    /// How it is known, with the sign of how it came out.
    fn checked(&mut self, row: &OutcomeRow) -> Words<'a> {
        let theme = self.pen.theme;
        let line = match row.stands {
            OutcomeStands::Holds => self
                .words()
                .tone(Tone::Success, theme.node_glyph("done"))
                .plain(" "),
            OutcomeStands::Fails => self
                .words()
                .tone(Tone::Danger, theme.node_glyph("failed"))
                .plain(" "),
            OutcomeStands::Open | OutcomeStands::Dropped => self.words(),
        };
        match &row.evidence {
            Some(evidence) => line.on(self.evidence(evidence)).quiet(&row.checked),
            None => line.quiet(&row.checked),
        }
    }

    // How it works.

    fn how(&mut self, heading: Option<&str>, text: Option<&str>, changed: bool, place: &PlanPlace) {
        let cells = self.cells();
        let Some(text) = text else {
            let heading = heading.map(|says| self.at(place).strong(says).off().changed(changed));
            let heading = heading.map(|says| says.wrapped(cells));
            self.push("", heading.unwrap_or_default());
            return;
        };
        let says = self.at(place).plain(text).off().changed(changed);
        self.push("", self.headed(heading, says.wrapped(cells)));
    }

    /// The parts of what is built. `after` says that there is something over them in the block.
    fn parts(&mut self, parts: Option<&TitledParts>, after: bool) {
        let Some(TitledParts { title, parts }) = parts else {
            return;
        };
        let mut lines = if after { vec![Vec::new()] } else { Vec::new() };
        lines.extend(self.words().strong(title).wrapped(self.cells()));
        lines.extend(self.drawing(&drawing::pieces(parts, self.cells())));
        self.push("parts", lines);
    }

    fn follow(&mut self, follow: Option<&FollowView>, after: bool) {
        let Some(FollowView { title, rows }) = follow else {
            return;
        };
        let mut lines = if after { vec![Vec::new()] } else { Vec::new() };
        lines.extend(self.words().strong(title).wrapped(self.cells()));
        let column = self.label_cells(rows.iter().map(|row| row.at.as_str()));
        for row in rows {
            let says = self.about(self.words().plain(&row.what), &row.steps);
            let says = says.wrapped(self.cells().saturating_sub(column));
            let at = self.words().quiet(&row.at);
            lines.extend(Self::labelled(&at, column, says));
        }
        self.push("follow", lines);
    }

    fn money(&mut self, heading: Option<&str>, money: &MoneyView) {
        let title = self.at(&money.place).plain(&money.title);
        let mut lines = title.wrapped(self.cells());
        lines.extend(self.drawing(&drawing::money(money, self.cells())));
        lines.extend(self.under(money.note.as_deref()));
        self.push("", self.headed(heading, lines));
    }

    // What the plan chose, what can go wrong and what it leaves.

    fn choice(&mut self, choice: &ChoiceView) -> Lines {
        // A note on a choice is about what the plan took.
        let question = if choice.options.iter().any(|option| option.picked) {
            self.words().strong(&choice.question)
        } else {
            self.at(&choice.place).strong(&choice.question).off()
        };
        let question = self.about(question, &choice.steps).changed(choice.changed);
        let mut lines = question.wrapped(self.cells());
        if let Some(width) = self.cells_of_an_option(choice) {
            lines.extend(self.compared(choice, width));
            return lines;
        }
        let cells = self.cells().saturating_sub(UNDER);
        let column = self.label_cells(choice.compared_on.iter().map(String::as_str));
        for option in &choice.options {
            let mut says = self.option(option, &choice.place);
            if let Some(link) = &option.link {
                says = self.linked(says, link);
            }
            lines.extend(self.sign_of(option).before(UNDER, says.wrapped(cells)));
            for (on, value) in choice.compared_on.iter().zip(&option.values) {
                let value = self.words().plain(value);
                let value = value.wrapped(cells.saturating_sub(column));
                let value = Self::labelled(&self.words().quiet(on), column, value);
                lines.extend(indented(UNDER, value));
            }
        }
        lines
    }

    fn sign_of(&self, option: &OptionView) -> Words<'a> {
        let theme = self.pen.theme;
        if option.picked {
            self.words().tone(Tone::Accent, theme.in_force_glyph())
        } else {
            self.words().quiet(theme.not_in_force_glyph())
        }
    }

    fn option(&self, option: &OptionView, place: &PlanPlace) -> Words<'a> {
        let line = match option.picked {
            true => self.at(place).strong(&option.name).off(),
            false => self.words().plain(&option.name),
        };
        if option.says.is_empty() {
            return line;
        }
        line.apart().quiet(&option.says)
    }

    /// The cells of what the options are compared on, at their left.
    const fn cells_of_a_criterion(&self) -> usize {
        self.cells() / 4
    }

    /// The cells each option gets beside the others. Nothing where they go one under another: there
    /// is nothing to compare them on, or there are too many of them to read any.
    fn cells_of_an_option(&self, choice: &ChoiceView) -> Option<usize> {
        /// Cells the values and the name of an option take without a word cut in two.
        const LEAST: usize = 14;
        if !self.is_wide() || choice.compared_on.is_empty() {
            return None;
        }
        let options = choice.options.len().max(1);
        let left = self.cells() - self.cells_of_a_criterion();
        let width = left.saturating_sub(GAP * options) / options;
        (width >= LEAST).then_some(width)
    }

    /// The options side by side, over what each one means for each thing they are compared on.
    fn compared(&mut self, choice: &ChoiceView, width: usize) -> Lines {
        let label = self.cells_of_a_criterion();
        let mut cells = vec![(Lines::new(), label)];
        for option in &choice.options {
            let says = self.option(option, &choice.place);
            let says = says.wrapped(width.saturating_sub(UNDER));
            cells.push((self.sign_of(option).before(UNDER, says), width));
        }
        let mut lines = beside(cells, GAP);
        for (at, on) in choice.compared_on.iter().enumerate() {
            let mut cells = vec![(self.words().quiet(on).wrapped(label), label)];
            for option in &choice.options {
                let value = option.values.get(at).map(String::as_str);
                let value = value.unwrap_or_default();
                let value = match option.picked {
                    true => self.words().strong(value),
                    false => self.words().plain(value),
                };
                cells.push((value.wrapped(width), width));
            }
            lines.extend(beside(cells, GAP));
        }
        let mut cells = vec![(Lines::new(), label)];
        for option in &choice.options {
            let link = option.link.as_ref();
            let says = link.map(|link| self.linked(self.words(), link));
            let says = says.unwrap_or_else(|| self.words());
            cells.push((says.wrapped(width), width));
        }
        lines.extend(beside(cells, GAP));
        lines
    }

    fn risks(&mut self, heading: Option<&str>, heads: &[String], risks: &[RiskRow]) {
        let width = self.cells().saturating_sub(2 * GAP) / 3;
        let named = if self.is_wide() {
            let cells = heads.iter();
            let cells = cells.map(|head| (self.words().quiet(head).wrapped(width), width));
            beside(cells.collect(), GAP)
        } else {
            Lines::new()
        };
        self.push("", self.headed(heading, named));
        for row in risks {
            let what = self.at(&row.place).strong(&row.what).off();
            let what = self.about(what, &row.steps).changed(row.changed);
            let shows = self.words().plain(&row.shows);
            let then = self.words().plain(&row.then);
            let lines = if self.is_wide() {
                let cells = [what, shows, then].map(|says| (says.wrapped(width), width));
                beside(cells.into(), GAP)
            } else {
                let mut lines = what.wrapped(self.cells());
                let cells = self.cells().saturating_sub(UNDER);
                for (head, says) in heads.iter().skip(1).zip([&row.shows, &row.then]) {
                    let says = self.words().quiet(head).apart().plain(says);
                    lines.extend(indented(UNDER, says.wrapped(cells)));
                }
                lines
            };
            self.push(row.place.to_string(), lines);
        }
    }

    fn limits(&mut self, heading: Option<&str>, groups: &[LimitGroup]) {
        self.push("", self.headed(heading, Lines::new()));
        let column = self.label_cells(groups.iter().map(|group| group.name.as_str()));
        let (column, cells) = if self.is_wide() {
            (column, self.cells().saturating_sub(column))
        } else {
            (UNDER, self.cells().saturating_sub(UNDER))
        };
        for group in groups {
            for (at, row) in group.rows.iter().enumerate() {
                let says = self.limit(row).wrapped(cells);
                let name = self.words().quiet(&group.name);
                let lines = match (at, self.is_wide()) {
                    (0, true) => Self::labelled(&name, column, says),
                    (0, false) => {
                        let mut lines = name.wrapped(self.cells());
                        lines.extend(indented(column, says));
                        lines
                    }
                    _ => indented(column, says),
                };
                self.push(row.place.to_string(), lines);
            }
        }
    }

    fn limit(&mut self, row: &LimitRow) -> Words<'a> {
        let line = self.at(&row.place);
        let mut line = match &row.what {
            Some(what) => line.strong(what).off().plain(" "),
            None => line,
        };
        if row.unprotected {
            line = line.tone(Tone::Warning, sign::UNPROTECTED).apart();
        }
        let line = self.about(line.plain(&row.says).off(), row.step.as_slice());
        let line = line.changed(row.changed);
        match &row.link {
            Some(link) => self.linked(line, link),
            None => line,
        }
    }
}
