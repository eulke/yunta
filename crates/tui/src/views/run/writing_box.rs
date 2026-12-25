//! The one place at the bottom of the window where a person writes to the run, answers it and
//! signs. It is one box at every moment: only what stands around its text changes.
//!
//! A [`Desk`] is the box before it has a height. Its question goes on the frame, or in its first
//! rows when it is longer; what explains it scrolls; and the text and the buttons stay. So on a
//! short terminal a person loses sight of what explains, never of what is asked or of the way to
//! answer.

use std::collections::BTreeMap;
use std::sync::Arc;

use ratatui::style::Modifier;
use ratatui::text::Span;
use surco_tokens::Tone;
use yunta_domain::event::DecisionKind;
use yunta_protocol::thread::AddresseeKind;
use yunta_render::plan::format_operation_input_entry;
use yunta_render::run_window::{
    Acknowledge, Button, Confirmation, KeptNote, LimitForm, LineTone, NoteGoing, NoteStanding,
    Press, TonedLine, Writing, WritingBox, READ_AGAIN, UNCHECKED_INPUTS,
};

use super::super::text_box::written_text;
use super::pen::{after, indented, rows, Pen, RowInk};
use super::thread::shifted_by;
use crate::geometry::display_width;
use crate::intent::TextEditBuffer;
use crate::state::run::laid::{Piece, PieceId, Roll, Row, Stop};
use crate::state::run::{step_words, RunScreen};

/// The rows a question takes over what scrolls. A longer one scrolls with the rest.
const QUESTION_ROWS: usize = 3;

/// The cells the frame and the space inside it take from a row.
pub(super) const FRAME_CELLS: usize = 4;

/// The cells between two buttons.
const BUTTON_GAP: usize = 2;

/// The box before it has a height.
#[derive(Default)]
pub(super) struct Desk {
    /// On the frame, at its left and at its right.
    pub(super) title: Option<Row>,
    pub(super) corner: Option<Row>,
    /// The first rows, which stay.
    pub(super) top: Vec<Row>,
    pub(super) scrolls: Roll,
    /// The last rows, which stay.
    pub(super) stays: Vec<Row>,
    /// Where the text cursor is in what stays, by row and cell.
    pub(super) cursor: Option<(usize, usize)>,
    pub(super) framed: bool,
}

impl Desk {
    fn scroll(&mut self, name: &'static str, rows: Vec<Row>) {
        if !rows.is_empty() {
            let piece = Piece::new(PieceId::Loose(name), rows);
            self.scrolls.push(Arc::new(piece));
        }
    }

    fn scroll_piece(&mut self, piece: Piece) {
        self.scrolls.push(Arc::new(piece));
    }

    /// The rows it takes with everything on display.
    pub(super) fn rows(&self) -> usize {
        self.stay() + self.scrolls.rows()
    }

    /// The rows that stay whatever its height is.
    pub(super) fn stay(&self) -> usize {
        let frame = if self.framed { 2 } else { 0 };
        self.top.len() + self.stays.len() + frame
    }
}

/// The box of `screen` as it is, with at most `text_rows` of the text a person writes.
pub(super) fn desk(screen: &RunScreen, pen: Pen<'_>, text_rows: usize) -> Desk {
    let paints = Paints {
        screen,
        pen: pen.narrower(FRAME_CELLS),
        text_rows,
    };
    match &screen.desk {
        // The thread is on its way, and the box has its place.
        WritingBox::Reading => Desk {
            stays: vec![Row::default(), Row::default()],
            framed: true,
            ..Desk::default()
        },
        WritingBox::ReadOnly(says) => Desk {
            stays: rows(pen.narrower(FRAME_CELLS / 2).muted(says)),
            ..Desk::default()
        },
        WritingBox::Writing(writing) => paints.writing(writing),
        WritingBox::Confirming(open) => paints.confirming(open),
    }
}

struct Paints<'a> {
    screen: &'a RunScreen,
    pen: Pen<'a>,
    text_rows: usize,
}

impl Paints<'_> {
    fn toned(&self, lines: &[TonedLine]) -> Vec<Row> {
        toned(self.pen, lines)
    }

    /// Puts what the box is about on the frame, or in its first rows when it is too long.
    fn about(&self, desk: &mut Desk, sign: &str, tone: Tone, words: &str) {
        let theme = self.pen.theme;
        let corner = desk.corner.as_ref().map_or(0, |row| row.line.width() + 3);
        let words = words.trim();
        let style = match tone {
            Tone::Default | Tone::Muted => theme.primary(),
            tone => theme.tone(tone).add_modifier(Modifier::BOLD),
        };
        let sign = if sign.is_empty() {
            String::new()
        } else {
            format!("{sign} ")
        };
        let title = (self.pen.row())
            .say(sign.clone(), theme.tone(tone))
            .all(self.pen.line(words, style));
        if title.used + corner <= self.pen.cells && !words.contains('\n') {
            desk.title = Some(self.pen.end(title));
            return;
        }
        let pen = self.pen.narrower(display_width(&sign));
        let lines = pen.prose(words, style);
        let is_short = lines.len() <= QUESTION_ROWS;
        let lines = after(Span::styled(sign, theme.tone(tone)), lines);
        if is_short {
            desk.top = lines;
        } else {
            desk.scroll("question", lines);
        }
    }

    /// What the box says about its heading, in line with the words after the sign.
    fn under_the_heading(&self, writing: &Writing) -> Vec<Row> {
        let (sign, _) = self.sign_of(&writing.to);
        let by = match &writing.heading {
            Some(_) if !sign.is_empty() => display_width(sign) + 1,
            _ => 0,
        };
        shifted_by(by, toned(self.pen.narrower(by), &writing.details))
    }

    fn writing(&self, writing: &Writing) -> Desk {
        let theme = self.pen.theme;
        let mut desk = Desk {
            framed: true,
            ..Desk::default()
        };
        if let Some((words, next)) = &writing.which {
            let stop = Stop::OtherDecision(next.clone());
            let row = self.pen.row();
            let row = row.stop(stop, self.pen.clean(words), theme.tone(Tone::Accent));
            desk.corner = Some(self.pen.end(row));
        }
        if let Some(heading) = &writing.heading {
            let (sign, tone) = self.sign_of(&writing.to);
            self.about(&mut desk, sign, tone, heading);
        }
        desk.scroll("done", self.toned(&writing.done));
        desk.scroll("details", self.under_the_heading(writing));
        desk.scroll("inputs", self.unchecked(&writing.unchecked_inputs));
        for (at, note) in writing.notes.iter().enumerate() {
            let id = PieceId::part("notes", format!("{at:04}"));
            desk.scroll_piece(Piece::new(id, self.kept_note(at, note)));
        }

        if let Some(amount) = &writing.amount {
            let field = self.field(
                amount.label,
                Stop::Amount,
                &self.screen.texts.amount,
                &amount.proposed,
            );
            self.stay_with(&mut desk, vec![field]);
        }
        if let Some(quote) = &writing.quote {
            let row = (self.pen.row())
                .say(theme.passage_bar(), theme.tone(Tone::Accent))
                .gap(1)
                .say(self.pen.clean(quote), theme.tone(Tone::Accent))
                .gap(1)
                .stop(Stop::DropQuote, theme.words("×"), theme.muted());
            let keep = if writing.keeps_note {
                self.button(Stop::KeepNote, "Keep note", false)
            } else {
                self.pen.row()
            };
            desk.stays.push(self.pen.between(row, keep));
        }
        let written = written_text(
            &self.screen.texts.text,
            &writing.placeholder,
            self.pen.cells,
            self.text_rows,
            theme,
        );
        if self.screen.field() == Some(Stop::Text) {
            let (row, cell) = written.cursor;
            desk.cursor = Some((desk.stays.len() + row, cell));
        }
        let mut stop = Some(Stop::Text);
        for line in written.lines {
            let row = Row::plain(line);
            desk.stays.push(match stop.take() {
                // The whole row is the text, an empty one too.
                Some(stop) => whole_row(stop, row),
                None => row,
            });
        }
        if let Some(off) = &writing.off {
            desk.stays.extend(self.toned(std::slice::from_ref(off)));
        } else {
            for why in why_off(writing) {
                desk.stays.extend(rows(self.pen.muted(&why)));
            }
        }
        desk.stays.extend(self.bar(writing));
        desk
    }

    fn stay_with(&self, desk: &mut Desk, fields: Vec<(Row, Option<usize>)>) {
        for (row, cursor) in fields {
            if let Some(cell) = cursor {
                desk.cursor = Some((desk.stays.len(), cell));
            }
            desk.stays.push(row);
        }
    }

    /// What asks: a decision, a failure, some questions, or a run that stands still.
    fn sign_of(&self, to: &AddresseeKind) -> (&'static str, Tone) {
        let theme = self.pen.theme;
        let AddresseeKind::Decision { decision } = to else {
            return (theme.node_glyph("stopped"), Tone::Muted);
        };
        let run = self.screen.window.run();
        let mut decisions = run.iter().flat_map(|run| &run.decisions);
        match decisions
            .find(|held| held.id == *decision)
            .map(|held| held.kind)
        {
            Some(DecisionKind::Failure) => ("!", Tone::Danger),
            Some(DecisionKind::Questions) => ("?", Tone::Warning),
            _ => (theme.node_glyph("waiting"), Tone::Warning),
        }
    }

    fn unchecked(&self, inputs: &BTreeMap<String, String>) -> Vec<Row> {
        if inputs.is_empty() {
            return Vec::new();
        }
        let theme = self.pen.theme;
        let mut painted = rows(self.pen.prose(UNCHECKED_INPUTS, theme.tone(Tone::Warning)));
        let pen = self.pen.narrower(2);
        for (key, value) in inputs {
            let entry = format_operation_input_entry(key, value);
            painted.extend(indented(2, pen.verbatim(&entry, theme.body())));
        }
        painted
    }

    /// A note that goes with the answer: its place, its words and what became of it.
    fn kept_note(&self, at: usize, note: &KeptNote) -> Vec<Row> {
        let theme = self.pen.theme;
        let (mine, bad) = match &note.standing {
            NoteStanding::Kept { by } => (by.is_none(), false),
            NoteStanding::Keeping => (false, false),
            NoteStanding::NotKept { .. } => (true, true),
            NoteStanding::Private => (true, false),
        };
        let bar = (self.pen.row())
            .say(theme.passage_bar(), theme.tone(Tone::Accent))
            .gap(1);
        let place = self.pen.clean(&note.place);
        let left = if mine {
            bar.stop(Stop::OpenNote(at), place, theme.tone(Tone::Accent))
        } else {
            bar.say(place, theme.muted())
        };
        let right = if note.removable() {
            self.pen
                .row()
                .stop(Stop::RemoveNote(at), "Remove", theme.muted())
        } else {
            self.pen.row()
        };
        let mut painted = vec![self.pen.between(left, right)];
        let pen = self.pen.narrower(2);
        painted.extend(indented(2, pen.body(&note.words)));
        let tone = if bad { Tone::Danger } else { Tone::Muted };
        painted.extend(indented(2, pen.prose(&note.says(), theme.tone(tone))));
        painted
    }

    /// A field of one line after its name, and the cell of the cursor while a person writes in it.
    fn field(
        &self,
        label: &str,
        stop: Stop,
        text: &TextEditBuffer,
        placeholder: &str,
    ) -> (Row, Option<usize>) {
        let theme = self.pen.theme;
        let row = self.pen.row().say(label, theme.muted()).gap(2);
        let from = row.used;
        let width = self.pen.cells.saturating_sub(from).max(1);
        let written = written_text(text, placeholder, width, 1, theme);
        let writes = self.screen.field().as_ref() == Some(&stop);
        let line = written.lines.into_iter().next().unwrap_or_default();
        let words: String = line.to_string();
        let style = line.spans.first().map_or(theme.body(), |span| span.style);
        // An empty field with nothing proposed is still somewhere to stand.
        let words = if words.is_empty() {
            " ".to_string()
        } else {
            words
        };
        let row = row.stop(stop, words, style);
        let cursor = writes.then_some(from + written.cursor.1);
        (self.pen.end(row), cursor)
    }

    fn button(&self, stop: Stop, label: &str, main: bool) -> RowInk {
        let theme = self.pen.theme;
        let [starts, ends] = theme.button_frame();
        let words = format!("{starts}{}{ends}", self.pen.clean(label));
        self.pen.row().stop(stop, words, theme.button(main))
    }

    /// Whom it goes to at the left, and what can be done with it at the right, with the way
    /// forward last.
    fn bar(&self, writing: &Writing) -> Vec<Row> {
        let theme = self.pen.theme;
        let mut left: Vec<RowInk> = Vec::new();
        let chosen = writing.recipients.iter().find(|to| to.chosen);
        if writing.recipients.len() > 1 {
            let label = chosen.map_or("", |to| to.label.as_str());
            let words = format!("{} {}", self.pen.clean(label), theme.opens_glyph());
            left.push(self.pen.row().stop(Stop::Recipient, words, theme.muted()));
        } else if let Some(alone) = writing.recipients.first() {
            // What stands over the text already tells whom an answer or another run is for.
            let agent = matches!(
                writing.to,
                AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. }
            );
            if agent {
                left.push(
                    self.pen
                        .row()
                        .say(self.pen.clean(&alone.label), theme.muted()),
                );
            }
        }
        if let Some(note) = &writing.note {
            left.push(self.pen.row().say(self.pen.clean(note), theme.muted()));
        }
        let aside = |button: &&Button| button.press == Press::AskInSideChat;
        let button = |button: &Button| self.act(writing, button);
        left.extend(writing.buttons.iter().filter(aside).map(button));
        let mut right: Vec<&Button> = writing.buttons.iter().filter(|held| !aside(held)).collect();
        // A decision says first what goes forward.
        if matches!(writing.to, AddresseeKind::Decision { .. }) {
            right.reverse();
        }
        let right = right.into_iter().flat_map(|held| self.way(writing, held));
        self.sides(left, right.collect())
    }

    /// A button, after the pill with the model it goes on with when it has one. Both share a row
    /// where they fit.
    fn way(&self, writing: &Writing, button: &Button) -> Vec<RowInk> {
        let theme = self.pen.theme;
        let act = self.act(writing, button);
        let Some(model) = &button.model else {
            return vec![act];
        };
        let opens = format!(" {}", theme.opens_glyph());
        let label = self.pen.narrower(display_width(&opens)).short(&model.label);
        let style = if writing.off.is_some() {
            theme.muted()
        } else {
            theme.body()
        };
        let pill = (self.pen.row()).stop(Stop::Model, format!("{label}{opens}"), style);
        if pill.used + BUTTON_GAP + act.used <= self.pen.cells {
            vec![pill.gap(BUTTON_GAP).then(act)]
        } else {
            vec![pill, act]
        }
    }

    /// A button of the box: the digit that presses it, what it does and where the run goes then.
    fn act(&self, writing: &Writing, button: &Button) -> RowInk {
        let theme = self.pen.theme;
        let mut words = button.label.clone();
        if let Some(to) = &button.to {
            words = format!("{words} → {to}");
        }
        if button.recommended {
            words.push_str(" · recommended");
        }
        let stop = Stop::Button(button.press.clone());
        let off = writing.off.is_some() || button.off.is_some();
        let row = match self.screen.digit_of(&button.press) {
            // The digit of an option that is withheld asks about it again.
            Some(digit) if writing.off.is_none() => {
                let answers = !off && self.screen.digits_answer();
                let tone = if answers { Tone::Accent } else { Tone::Muted };
                self.pen
                    .row()
                    .say(digit.to_string(), theme.tone(tone))
                    .gap(1)
            }
            _ => self.pen.row(),
        };
        if off {
            let [starts, ends] = theme.button_frame();
            let words = format!("{starts}{}{ends}", self.pen.clean(&words));
            return row.stop(stop, words, theme.muted());
        }
        row.then(self.button(stop, &words, button.main))
    }

    /// `left` and `right` in one row when they fit, else each in its own, `right` against the right
    /// side.
    fn sides(&self, left: Vec<RowInk>, right: Vec<RowInk>) -> Vec<Row> {
        let left = self.lines_of(left);
        let right = self.lines_of(right);
        let blank = || self.pen.row();
        if let ([one], [other]) = (left.as_slice(), right.as_slice()) {
            if one.used + other.used + BUTTON_GAP <= self.pen.cells {
                let (mut left, mut right) = (left, right);
                let left = left.pop().unwrap_or_default();
                let right = right.pop().unwrap_or_default();
                return vec![self.pen.between(left, right)];
            }
        }
        let left = left.into_iter().map(|row| self.pen.end(row));
        let right = right.into_iter().map(|row| self.pen.between(blank(), row));
        left.chain(right).collect()
    }

    /// `parts` side by side, in as many rows as they need.
    fn lines_of(&self, parts: Vec<RowInk>) -> Vec<RowInk> {
        let mut lines: Vec<RowInk> = Vec::new();
        for part in parts {
            match lines.last_mut() {
                Some(last) if last.used + BUTTON_GAP + part.used <= self.pen.cells => {
                    *last = std::mem::take(last).gap(BUTTON_GAP).then(part);
                }
                _ => lines.push(part),
            }
        }
        lines
    }

    // Before anything is signed.

    fn confirming(&self, open: &Confirmation) -> Desk {
        let mut desk = Desk {
            framed: true,
            ..Desk::default()
        };
        self.about(&mut desk, "", Tone::Default, &open.title);
        desk.scroll("lines", self.toned(&open.lines));
        desk.scroll("inputs", self.unchecked(&open.unchecked_inputs));
        desk.scroll("answers", self.toned(&open.answers));
        for (at, note) in open.notes.iter().enumerate() {
            let id = PieceId::part("notes", format!("{at:04}"));
            desk.scroll_piece(Piece::new(id, self.going(note)));
        }
        if let Some(limit) = &open.limit {
            desk.scroll_piece(self.limit(limit));
        }
        if let Some(asks) = &open.acknowledge {
            desk.scroll("unopened", self.unopened(asks));
        }

        desk.stays.extend(rows(self.pen.muted(&open.signs)));
        if let Some(refused) = &open.refused {
            let lines = self.pen.prose(refused, self.pen.theme.tone(Tone::Danger));
            desk.stays.extend(rows(lines));
        }
        if let Some(blocked) = &open.blocked {
            desk.stays.extend(rows(self.pen.body(blocked)));
        }
        let main = if open.reads_again {
            self.button(Stop::ReadAgain, READ_AGAIN, true)
        } else if open.blocked.is_some() {
            let [starts, ends] = self.pen.theme.button_frame();
            let words = format!("{starts}{}{ends}", self.pen.clean(&open.confirm));
            self.pen
                .row()
                .stop(Stop::Confirm, words, self.pen.theme.muted())
        } else {
            self.button(Stop::Confirm, &open.confirm, true)
        };
        let back = self.button(Stop::Back, "Back", false);
        desk.stays.extend(self.sides(vec![back], vec![main]));
        desk
    }

    /// A note that goes with an answer, and who gets it.
    fn going(&self, note: &NoteGoing) -> Vec<Row> {
        let theme = self.pen.theme;
        let place = (self.pen.row())
            .say(theme.passage_bar(), theme.tone(Tone::Accent))
            .gap(1)
            .say(self.pen.clean(&note.place), theme.tone(Tone::Accent));
        let mut painted = vec![self.pen.end(place)];
        let pen = self.pen.narrower(2);
        painted.extend(indented(2, pen.body(&note.words)));
        painted.extend(indented(
            2,
            toned_lines(pen, std::slice::from_ref(&note.goes)),
        ));
        if let Some(warning) = note.warning {
            painted.extend(indented(2, pen.prose(warning, theme.tone(Tone::Warning))));
        }
        painted
    }

    /// What `Raise a limit…` asks for.
    fn limit(&self, limit: &LimitForm) -> Piece {
        let theme = self.pen.theme;
        let picks = |label: &str, stop: Stop, words: &str| {
            let words = format!("{} {}", self.pen.clean(words), theme.opens_glyph());
            let row = self.pen.row().say(label, theme.muted()).gap(2);
            self.pen.end(row.stop(stop, words, theme.body()))
        };
        let caps = limit.caps.iter().find(|(cap, _)| *cap == limit.cap);
        let mut painted = vec![picks(
            "Limit",
            Stop::Cap,
            caps.map_or("", |(_, words)| words),
        )];
        if !limit.nodes.is_empty() {
            painted.push(picks("For  ", Stop::Node, &step_words(limit.node.as_ref())));
        }
        let text = &self.screen.texts.limit;
        // Without color an amount alone reads like one that is written.
        let example = format!("for example {}", limit.placeholder);
        let (row, cursor) = self.field("Add  ", Stop::LimitAmount, text, &example);
        let at = painted.len();
        painted.push(row);
        Piece {
            cursor: cursor.map(|cell| (at, cell)),
            ..Piece::new(PieceId::Loose("limit"), painted)
        }
    }

    /// The places nobody opened. Each opens from here, and the check goes on without them.
    fn unopened(&self, asks: &Acknowledge) -> Vec<Row> {
        let theme = self.pen.theme;
        let heading = self.pen.prose(&asks.heading, theme.tone(Tone::Warning));
        let mut painted = rows(heading);
        for place in asks.places.iter().filter(|place| !place.opened) {
            let row = self.pen.row().gap(2).stop(
                Stop::Place(place.id.clone()),
                self.pen.clean(&place.label),
                theme.tone(Tone::Accent),
            );
            painted.push(self.pen.end(row));
        }
        let check = if asks.accepted { "[x] " } else { "[ ] " };
        let words = self.pen.narrower(check.len()).body(asks.words);
        let mut words = after(ratatui::text::Span::styled(check, theme.body()), words);
        if let Some(first) = words.first_mut() {
            *first = whole_row(Stop::Accept, std::mem::take(first));
        }
        painted.extend(words);
        painted
    }
}

pub(super) const fn line_tone(tone: LineTone) -> Tone {
    match tone {
        LineTone::Plain => Tone::Default,
        LineTone::Good => Tone::Success,
        LineTone::Caution => Tone::Warning,
        LineTone::Bad => Tone::Danger,
    }
}

fn toned_lines(pen: Pen<'_>, lines: &[TonedLine]) -> Vec<ratatui::text::Line<'static>> {
    let lines = lines.iter();
    lines
        .flat_map(|line| pen.prose(&line.text, pen.theme.tone(line_tone(line.tone))))
        .collect()
}

pub(super) fn toned(pen: Pen<'_>, lines: &[TonedLine]) -> Vec<Row> {
    rows(toned_lines(pen, lines))
}

/// A row that is one thing from its first cell, with words in it or not.
pub(super) fn whole_row(stop: Stop, row: Row) -> Row {
    let cells = row.line.width().max(1);
    Row {
        spots: vec![crate::state::run::laid::Spot {
            stop,
            column: 0,
            cells,
        }],
        ..row
    }
}

/// Why each button that does nothing does nothing, where it does not show by itself: that
/// something has to be written does.
fn why_off(writing: &Writing) -> Vec<String> {
    let others: Vec<&Button> = (writing.buttons.iter())
        .filter(|button| button.press != Press::AskInSideChat)
        .collect();
    let wrote = !writing.text.trim().is_empty() || writing.quote.is_some();
    let waits = matches!(writing.to, AddresseeKind::NextAgent { .. });
    let mut says: Vec<String> = Vec::new();
    for button in &others {
        let Some(off) = &button.off else {
            continue;
        };
        if !(wrote || waits || matches!(button.press, Press::Option(_))) {
            continue;
        }
        let why = if others.len() > 1 {
            format!("{}: {off}", button.label)
        } else {
            off.clone()
        };
        if !says.contains(&why) {
            says.push(why);
        }
    }
    says
}
