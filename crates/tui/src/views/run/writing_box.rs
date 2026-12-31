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
use yunta_domain::mark::{Mark, Marked};
use yunta_render::mark::tone_of;
use yunta_render::plan::format_operation_input_entry;
use yunta_render::run_window::{
    Acknowledge, AmountField, Button, Confirmation, Granted, KeptNote, LeewayField, LeewayOptions,
    LeewayRow, LimitForm, LineTone, NoteGoing, NoteStanding, PlanFit, Press, TonedLine, Writing,
    WritingBox, READ_AGAIN, UNCHECKED_INPUTS,
};

use super::super::text_box::written_text;
use super::super::usage;
use super::super::ways::{Way, Ways, NAMES_AT};
use super::pen::{after, indented, rows, warning, Pen, RowInk, SIGN_CELLS};
use super::plan::words::{self, Words};
use super::thread::shifted_by;
use crate::geometry::display_width;
use crate::intent::TextEditBuffer;
use crate::state::run::laid::{Piece, PieceId, Roll, Row, Spot, Stop, WAYS};
use crate::state::run::{step_words, Keyboard, RunScreen};

/// The rows a question takes over what scrolls. A longer one scrolls with the rest.
const QUESTION_ROWS: usize = 3;

/// The cells the frame and the space inside it take from a row.
pub(super) const FRAME_CELLS: usize = 4;

/// The cells between two buttons.
const BUTTON_GAP: usize = 2;

/// An amount to write in a decision that proposes none. That is one about dollars, for a person who
/// may not see the prices.
const AN_AMOUNT: &str = "$5";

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

    /// Puts what the box is about on the frame, or in its first rows when it is too long, after the
    /// sign of `mark`.
    fn about(&self, desk: &mut Desk, mark: Option<Mark>, words: &str) {
        let theme = self.pen.theme;
        let corner = desk.corner.as_ref().map_or(0, |row| row.line.width() + 3);
        let words = words.trim();
        let style = match mark.map(tone_of) {
            None | Some(Tone::Muted) => theme.primary(),
            Some(tone) => theme.tone(tone).add_modifier(Modifier::BOLD),
        };
        let row = self.pen.row();
        let row = match mark {
            Some(mark) => row.say(theme.glyph(mark), theme.sign(mark)).gap(1),
            None => row,
        };
        let title = row.all(self.pen.line(words, style));
        if title.used + corner <= self.pen.cells && !words.contains('\n') {
            desk.title = Some(self.pen.end(title));
            return;
        }
        let sign = if mark.is_some() { SIGN_CELLS } else { 0 };
        let lines = self.pen.narrower(sign).prose(words, style);
        let is_short = lines.len() <= QUESTION_ROWS;
        let lines = match mark {
            Some(mark) => self.pen.with_sign(mark, lines),
            None => rows(lines),
        };
        if is_short {
            desk.top = lines;
        } else {
            desk.scroll("question", lines);
        }
    }

    /// How far the run goes by itself after the yes, in words of which some open the other ways.
    fn how_far(pen: Pen<'_>, leeway: &LeewayField) -> Vec<Row> {
        let theme = pen.theme;
        let line = &leeway.line;
        let sign = match leeway.options {
            Some(_) => theme.closes_glyph(),
            None => theme.opens_glyph(),
        };
        let only_here = line.only_here.as_deref().unwrap_or_default();
        let words = (Words::new(theme).plain(&line.before))
            .on(Stop::Leeway)
            // The sign goes with the last word, or a row could start with it.
            .tone(Tone::Accent, &format!("{}\u{a0}{sign}", line.opens))
            .off()
            .plain(&format!("{}{only_here}", line.after));
        words::rows(words.wrapped(pen.cells))
    }

    /// The ways the run can go, each a piece of its own: whoever stands on one sees all of it.
    fn ways<'a>(&self, desk: &mut Desk, by: usize, options: &'a LeewayOptions) {
        let pen = self.pen.narrower(by);
        let mut title = vec![Row::default()];
        title.extend(shifted_by(by, rows(pen.muted(&options.title))));
        desk.scroll(WAYS, title);
        let has_the_keys = self.screen.keyboard == Keyboard::Run;
        let on = self.screen.on.as_ref().filter(|_| has_the_keys);
        let way = |row: &'a LeewayRow| Way {
            name: &row.name,
            tag: None,
            says: &row.says,
            picked: row.picked,
            blocked: row.blocked.as_deref(),
            is_on: on == Some(&Stop::Way(row.choice)),
        };
        let ways: Vec<Way<'_>> = options.rows.iter().map(way).collect();
        let list = Ways::of(&ways, pen.cells, pen.theme);
        for (row, way) in options.rows.iter().zip(&ways) {
            let mut painted = rows(list.rows(way));
            if let Some(first) = painted.first_mut() {
                first.spots.push(Spot {
                    stop: Stop::Way(row.choice),
                    column: NAMES_AT,
                    cells: display_width(&pen.clean(way.name)),
                    goes_on: false,
                });
            }
            let id = PieceId::part(WAYS, row.choice.key());
            desk.scroll_piece(Piece::new(id, shifted_by(by, painted)));
        }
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
            self.about(&mut desk, Some(writing.asks.mark()), heading);
        }
        desk.scroll("done", self.toned(&writing.done));
        // In line with the words of the heading, after its sign.
        let by = writing.heading.as_ref().map_or(0, |_| SIGN_CELLS);
        let under = self.pen.narrower(by);
        if let Some(leeway) = &writing.leeway {
            desk.scroll("leeway", shifted_by(by, Self::how_far(under, leeway)));
        }
        desk.scroll("details", shifted_by(by, toned(under, &writing.details)));
        let options = writing.leeway.as_ref().and_then(|it| it.options.as_ref());
        if let Some(options) = options {
            self.ways(&mut desk, by, options);
        }
        if let Some(fit) = &writing.may_not_fit {
            desk.scroll("may not fit", self.may_not_fit(fit));
        }
        desk.scroll("inputs", self.unchecked(&writing.unchecked_inputs));
        for (at, note) in writing.notes.iter().enumerate() {
            let id = PieceId::part("notes", format!("{at:04}"));
            desk.scroll_piece(Piece::new(id, self.kept_note(at, note)));
        }

        if let Some(amount) = &writing.amount {
            let text = &self.screen.texts.amount;
            let empty = left_empty(amount, AN_AMOUNT);
            let field = self.field(amount.label, Stop::Amount, text, &empty);
            self.stay_with(&mut desk, vec![field]);
            desk.stays.extend(self.amounts(amount));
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
            for why in &writing.why_off {
                desk.stays.extend(rows(self.pen.muted(why)));
            }
        }
        desk.stays.extend(self.bar(writing));
        desk
    }

    /// The amounts to choose from, with the one in the field in bold, and where that one leaves the
    /// limit. A row each, because they stay under the field whatever the height of the terminal.
    fn amounts(&self, field: &AmountField) -> Vec<Row> {
        let theme = self.pen.theme;
        let choices = field.choices.iter().map(|choice| {
            let amount = self.pen.clean(&choice.amount);
            match (choice.chosen, theme.is_plain()) {
                (true, true) => self.pen.row().say(format!("[{amount}]"), theme.primary()),
                (true, false) => self.pen.row().say(amount, theme.primary()),
                (false, _) => self.pen.row().say(amount, theme.muted()),
            }
        });
        let choices = self.lines_of(choices.collect()).into_iter();
        let choices = choices.map(|row| self.pen.end(row));
        let granted = field.granted.as_ref().map(|granted| self.granted(granted));
        choices.chain(granted).collect()
    }

    /// `New limit $32, $5.55 left`, and the bar it leaves with a mark where the limit was.
    fn granted(&self, granted: &Granted) -> Row {
        let theme = self.pen.theme;
        let row = self
            .pen
            .row()
            .say(self.pen.clean(&granted.line), theme.body());
        let room = self.pen.cells.saturating_sub(row.used + usage::GAP);
        let bar = usage::raised(granted, room.min(usage::WIDEST_BAR), theme);
        if bar.is_empty() {
            return self.pen.end(row);
        }
        self.pen.end(row.gap(usage::GAP).all(bar))
    }

    fn may_not_fit(&self, fit: &PlanFit) -> Vec<Row> {
        let theme = self.pen.theme;
        let caution = theme.tone(Tone::Warning);
        let sign = Span::styled("! ", caution);
        let pen = self.pen.narrower(sign.width());
        let mut said = after(sign.clone(), pen.prose(fit.title, caution));
        said.extend(indented(sign.width(), pen.body(&fit.line)));
        let bar = usage::may_not_fit(fit, pen.cells.min(usage::WIDEST_BAR), theme);
        if !bar.is_empty() {
            said.extend(indented(sign.width(), vec![bar.into()]));
        }
        said
    }

    fn stay_with(&self, desk: &mut Desk, fields: Vec<(Row, Option<usize>)>) {
        for (row, cursor) in fields {
            if let Some(cell) = cursor {
                desk.cursor = Some((desk.stays.len(), cell));
            }
            desk.stays.push(row);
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
        let bar = (self.pen.row())
            .say(theme.passage_bar(), theme.tone(Tone::Accent))
            .gap(1);
        let place = self.pen.clean(&note.place);
        let row = self.pen.row();
        let (left, right) = if note.editable() {
            (
                bar.stop(Stop::OpenNote(at), place, theme.tone(Tone::Accent)),
                row.stop(Stop::RemoveNote(at), "Remove", theme.muted()),
            )
        } else {
            (bar.say(place, theme.muted()), row)
        };
        let mut painted = vec![self.pen.between(left, right)];
        let pen = self.pen.narrower(2);
        painted.extend(indented(2, pen.body(&note.words)));
        // by hand: whose the note is, which no word of a mark says
        let tone = match note.standing {
            NoteStanding::NotKept { .. } => Tone::Danger,
            _ => Tone::Muted,
        };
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

    /// Whom it goes to at the left, and what can be done with it at the right.
    fn bar(&self, writing: &Writing) -> Vec<Row> {
        let theme = self.pen.theme;
        let mut left: Vec<RowInk> = Vec::new();
        let chosen = writing.recipients.iter().find(|to| to.chosen);
        if writing.recipients.len() > 1 {
            let label = chosen
                .map(|to| self.screen.recipient_label(to))
                .unwrap_or_default();
            let opens = format!(" {}", theme.opens_glyph());
            let label = self.pen.narrower(display_width(&opens)).short(&label);
            let words = format!("{label}{opens}");
            left.push(self.pen.row().stop(Stop::Recipient, words, theme.muted()));
        } else if let Some(alone) = writing.recipients.first() {
            let label = self.pen.short(&self.screen.recipient_label(alone));
            left.push(self.pen.row().say(label, theme.muted()));
        }
        if let Some(note) = &writing.note {
            left.push(self.pen.row().say(self.pen.clean(note), theme.muted()));
        }
        let aside = |button: &&Button| button.press == Press::AskInSideChat;
        let button = |button: &Button| self.act(writing, button);
        left.extend(writing.buttons.iter().filter(aside).map(button));
        let right = writing.buttons.iter().filter(|held| !aside(held));
        let right = right.flat_map(|held| self.way(writing, held));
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
        let label =
            crate::theme::with_agent_profile(&model.label, None, model.role.as_str(), model.icon);
        let space = self.pen.narrower(display_width(&opens));
        let mut label = space.short(&label);
        if let (Some(_), Some(provider)) = (model.icon, &model.provider) {
            let full = space.clean(&format!("{label} · {provider}"));
            if display_width(&full) <= space.cells {
                label = full;
            }
        }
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
            let arrow = if to.is_return() { "↩" } else { "→" };
            words = format!("{words} {arrow} {}", to.node());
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
        self.about(&mut desk, None, &open.title);
        desk.scroll("lines", self.toned(&open.lines));
        if let Some(granted) = &open.granted {
            desk.scroll("granted", vec![self.granted(granted)]);
        }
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
        let empty = left_empty(&limit.amount, limit.placeholder);
        let (row, cursor) = self.field("Add  ", Stop::LimitAmount, text, &empty);
        let at = painted.len();
        painted.push(row);
        painted.extend(self.amounts(&limit.amount));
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

/// What a field of an amount says while it is empty. Without color an amount alone reads like one
/// that is written.
fn left_empty(field: &AmountField, example: &str) -> String {
    match field.proposed.as_str() {
        "" => format!("for example {example}"),
        proposed => format!("{proposed} if you leave it empty"),
    }
}

fn toned_lines(pen: Pen<'_>, lines: &[TonedLine]) -> Vec<ratatui::text::Line<'static>> {
    let lines = lines.iter();
    lines
        .flat_map(|line| pen.prose(&line.text, pen.theme.tone(line_tone(line.tone))))
        .collect()
}

pub(super) fn toned(pen: Pen<'_>, lines: &[TonedLine]) -> Vec<Row> {
    let said = lines.iter().map(|line| {
        let said = rows(toned_lines(pen, std::slice::from_ref(line)));
        match &line.opens {
            Some(path) => warning(said, path),
            None => said,
        }
    });
    said.flatten().collect()
}

/// A row that is one thing from its first cell, with words in it or not.
pub(super) fn whole_row(stop: Stop, row: Row) -> Row {
    let cells = row.line.width().max(1);
    Row {
        spots: vec![Spot {
            stop,
            column: 0,
            cells,
            goes_on: false,
        }],
        ..row
    }
}
