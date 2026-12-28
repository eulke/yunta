//! The run told from top to bottom: one entry of the daemon after another, in its order and its
//! words, and under them what the person sent and the run does not have yet.
//!
//! An entry is painted as [`Piece`]s, which keep their names while the run goes on: the card of a
//! plan is one piece for each task, and an open step one for each thing its agent said. A piece
//! that says what it said in the last frame is not painted again, so a run of hundreds of entries
//! costs what changed in it.
//!
//! What is asked in the box is not told here twice: an open decision shows its questions, or the
//! way to it while another one is in the box.

use std::sync::Arc;

use ratatui::style::Style;
use ratatui::text::Span;
use surco_tokens::Tone;
use yunta_domain::document::{FindingSeverity, PlanChoice};
use yunta_domain::event::RunFollows;
use yunta_domain::id::{DecisionId, RunId, SessionId};
use yunta_protocol::thread::{
    ChangedFile, CheckFailure, ChecksState, DecisionState, FactTone, PlanStanding, StepState,
    ThreadEntry, ThreadEntryBody, ThreadTask, ThreadTaskState,
};
use yunta_protocol::views::FindingView;
use yunta_render::relay::{Along, Relay, CHOOSE_WHO_TAKES_OVER};
use yunta_render::run_window::evidence::{
    choice_adds, earlier_attempts, empty_says, recovery_says, rest_says, short_commit,
    PRINTED_NOTHING,
};
use yunta_render::run_window::{
    checks_say, decision_says, failure_says, files_say, followed_says, follows_say, lines_changed,
    message_says, moved_says, opened_says, outcome_rows, plan_says, span, LineTone, MessageState,
    QuestionControl, QuestionRow, QuestionsCard, Said, StepAmount, TalkLine, Ticket, TonedLine,
    ToolGroup, ToolRow, ANSWER, SEND_AGAIN, TAKE_BACK,
};
use yunta_render::voice::CallStatus;

use super::super::figure::{explained, Inks};
use super::super::text_box::written_text;
use super::super::usage;
use super::pen::{after, behind, flow, indented, pressing, rows, Pen, RowInk, SIDES_GAP};
use crate::geometry::{display_width, keep_end};
use crate::state::run::laid::{How, Memo, Piece, PieceId, RelayAt, Roll, Row, StepColumns, Stop};
use crate::state::run::{Fold, RunScreen};

/// The rows of a request or a message that show before anybody asks for the rest: what it is
/// about, with the thread still in sight under it.
const WORDS_ROWS: usize = 6;

/// The files of a change that show before anybody asks for the rest: a screen of them.
const FILES_SHOWN: usize = 12;

/// The cells what is inside a step or under a card's title starts at.
const INSIDE: usize = 2;

/// The cells the words of a task and of a choice start at, after its number.
const NUMBERED: usize = 3;

/// The cells of the names of what an outcome says: the longest is `Pull request`.
const OUTCOME_NAMES: usize = 14;

/// The width from which what an agent used stands beside its limit. In less than this the name of
/// the step needs the cells.
const AMOUNT_AGAINST_FROM: usize = 60;

/// The rows a written answer takes at most: more than that is a note for the box.
const ANSWER_ROWS: usize = 3;

pub(super) fn tell(screen: &RunScreen, memo: &mut Memo, pen: Pen<'_>) -> Roll {
    let columns = StepColumns::of(screen, pen);
    let telling = Telling {
        screen,
        pen,
        columns,
    };
    let mut roll = Roll::default();
    let why = why_there_is_none(screen);
    if !why.is_empty() {
        let bad = pen.theme.tone(Tone::Danger);
        let said = why.iter().flat_map(|line| rows(pen.prose(&line.text, bad)));
        roll.push(Arc::new(Piece::new(
            PieceId::Loose("no thread"),
            said.collect(),
        )));
    }
    let mut roomy = false;
    for entry in screen.entries() {
        let apart = telling.stands_apart(entry);
        let pieces = telling.entry(entry, memo);
        if pieces.iter().all(|piece| piece.rows.is_empty()) {
            continue;
        }
        if roll.rows() > 0 && (apart || roomy) {
            roll.push(space(PieceId::part(&entry.id, "before")));
        }
        for piece in pieces {
            roll.push(piece);
        }
        roomy = apart;
    }
    for (ticket, piece) in telling.outgoing() {
        if roll.rows() > 0 {
            roll.push(space(PieceId::part("outgoing", format!("{ticket} before"))));
        }
        roll.push(Arc::new(piece));
    }
    roll
}

/// What the daemon said instead of a thread it could not give. It goes where the thread would.
pub(super) fn why_there_is_none(screen: &RunScreen) -> Vec<TonedLine> {
    if screen.window.thread().is_some() {
        return Vec::new();
    }
    let header = screen.window.header(screen.now).into_iter();
    let lines = header.flat_map(|header| header.lines);
    lines.filter(|line| line.tone == LineTone::Bad).collect()
}

/// What one session said and did, for whoever reads about the task it worked on with the others
/// of `row`.
pub(super) fn talk(
    screen: &RunScreen,
    memo: &mut Memo,
    pen: Pen<'_>,
    row: &[SessionId],
    session: &SessionId,
    working: bool,
) -> Vec<Arc<Piece>> {
    let mut pieces = Vec::new();
    let telling = Telling {
        screen,
        pen,
        columns: StepColumns::default(),
    };
    telling.talk("evidence", row, session, working, memo, &mut pieces);
    pieces
}

fn space(id: PieceId) -> Arc<Piece> {
    Arc::new(Piece::new(id, vec![Row::default()]))
}

struct Telling<'a> {
    screen: &'a RunScreen,
    pen: Pen<'a>,
    columns: StepColumns,
}

/// What an agent at work used of a limit of its own, or what the step cost.
fn step_amount(screen: &RunScreen, entry: &ThreadEntry, pen: Pen<'_>) -> Vec<Span<'static>> {
    let theme = pen.theme;
    match screen.window.step_amount(&entry.body) {
        None => Vec::new(),
        Some(StepAmount::Cost(cost)) => vec![Span::styled(pen.clean(cost), theme.muted())],
        Some(StepAmount::OfItsLimit(meter)) if pen.cells < AMOUNT_AGAINST_FROM => {
            usage::figure(meter, theme)
        }
        Some(StepAmount::OfItsLimit(meter)) => usage::amount(meter, theme),
    }
}

/// How long a step took, or has been at work.
fn step_took(screen: &RunScreen, entry: &ThreadEntry) -> Option<String> {
    let ThreadEntryBody::Step {
        state, ended_at, ..
    } = &entry.body
    else {
        return None;
    };
    let until = match (ended_at, state) {
        (Some(ended), _) => *ended,
        (None, StepState::Working) => screen.now,
        (None, _) => return None,
    };
    let took = until.as_millis() - entry.at.as_millis();
    u64::try_from(took).ok().map(span)
}

impl StepColumns {
    /// The columns every step of the run lines up in.
    fn of(screen: &RunScreen, pen: Pen<'_>) -> Self {
        let mut columns = Self::default();
        for entry in screen.entries() {
            let amount = step_amount(screen, entry, pen);
            columns.amount = columns.amount.max(usage::cells(&amount));
            let took = step_took(screen, entry).unwrap_or_default();
            columns.time = columns.time.max(display_width(&took));
        }
        columns
    }
}

impl Telling<'_> {
    /// Whether an entry has an empty row before and after it: a card and the words of a person do,
    /// and a line does not.
    fn stands_apart(&self, entry: &ThreadEntry) -> bool {
        match &entry.body {
            ThreadEntryBody::Request { .. }
            | ThreadEntryBody::Message { .. }
            | ThreadEntryBody::Changes { .. }
            | ThreadEntryBody::Outcome { .. } => true,
            ThreadEntryBody::Step { .. } => self.screen.is_step_open(entry),
            ThreadEntryBody::Plan { standing, .. } => *standing != PlanStanding::Replaced,
            ThreadEntryBody::Checks { state, .. } => *state == ChecksState::Failed,
            ThreadEntryBody::Decision { state, .. } => match state {
                DecisionState::Open { .. } => true,
                DecisionState::Answered { text, notes, .. } => text.is_some() || !notes.is_empty(),
                DecisionState::Closed => false,
            },
            ThreadEntryBody::Fact { .. } | ThreadEntryBody::FollowedBy { .. } => false,
        }
    }

    fn entry(&self, entry: &ThreadEntry, memo: &mut Memo) -> Vec<Arc<Piece>> {
        let id = &entry.id;
        let open = |fold: Fold| self.screen.is_open(&fold, false);
        match &entry.body {
            ThreadEntryBody::Request { text, follows, .. } => {
                let whole = open(Fold::Words(id.clone()));
                let paint = || self.request(id, text, follows.as_ref(), whole);
                memo.entry(entry, How::Whole(whole), paint).to_vec()
            }
            ThreadEntryBody::Message {
                to,
                by,
                text,
                interrupts,
                ..
            } => {
                let whole = open(Fold::Words(id.clone()));
                let paint = || {
                    let mut rows = self.words(id, text, whole);
                    let who = if by == "you" {
                        String::new()
                    } else {
                        format!("{by} · ")
                    };
                    let says = format!("{who}{}", message_says(to, *interrupts));
                    rows.extend(self.under(&says));
                    vec![Piece::new(PieceId::Entry(id.clone()), rows).counted()]
                };
                memo.entry(entry, How::Whole(whole), paint).to_vec()
            }
            ThreadEntryBody::Step { state, .. } => {
                if self.screen.is_step_open(entry) {
                    self.open_step(entry, memo)
                } else if *state == StepState::Working {
                    vec![Arc::new(self.step_line(entry, false))]
                } else {
                    let paint = || vec![self.step_line(entry, false)];
                    memo.entry(entry, How::Step(self.columns), paint).to_vec()
                }
            }
            ThreadEntryBody::Plan { choices, .. } => {
                let is_open =
                    |choice: &PlanChoice| open(Fold::Choice(id.clone(), choice.id.clone()));
                let how = How::Plan {
                    choices: choices.iter().map(is_open).collect(),
                    quotes: choices.iter().map(|it| self.quotes(id, it)).collect(),
                    rest: self.rest_of_the_plan(id),
                    notes: self.screen.window.notes(),
                };
                memo.entry(entry, how, || self.plan(entry)).to_vec()
            }
            ThreadEntryBody::Checks { state, .. } => {
                if *state == ChecksState::Working {
                    self.checks(entry).into_iter().map(Arc::new).collect()
                } else {
                    memo.entry(entry, How::Still, || self.checks(entry))
                        .to_vec()
                }
            }
            ThreadEntryBody::Decision { state, .. } => {
                if matches!(state, DecisionState::Open { .. }) {
                    let pieces = self.open_decision(entry).into_iter();
                    pieces.map(Arc::new).collect()
                } else {
                    memo.entry(entry, How::Still, || self.decided(entry))
                        .to_vec()
                }
            }
            ThreadEntryBody::Changes { files, .. } => {
                let whole = open(Fold::Files(id.clone()));
                let paint = || self.changes(id, files, whole);
                memo.entry(entry, How::Whole(whole), paint).to_vec()
            }
            ThreadEntryBody::Fact { text, tone } => {
                let paint = || vec![self.fact(id, "", text, *tone)];
                memo.entry(entry, How::Still, paint).to_vec()
            }
            ThreadEntryBody::Outcome { .. } => memo
                .entry(entry, How::Still, || self.outcome(entry))
                .to_vec(),
            ThreadEntryBody::FollowedBy { run } => {
                let paint = || vec![self.followed_by(id, run)];
                memo.entry(entry, How::Still, paint).to_vec()
            }
        }
    }

    // What a person said.

    /// The words of a person, after the sign that says so. Long ones show their start.
    fn words(&self, entry: &str, text: &str, whole: bool) -> Vec<Row> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let theme = self.pen.theme;
        let accent = theme.tone(Tone::Accent);
        let sign = format!("{} ", theme.said_glyph());
        let sign = ratatui::text::Span::styled(sign, accent);
        let pen = self.pen.narrower(sign.width());
        let mut lines = pen.prose(text.trim(), accent);
        let left = lines.len().saturating_sub(WORDS_ROWS);
        // The row that offers the rest has to spare more than itself, and to have a name.
        let folds = left > 1 && !entry.is_empty();
        if folds && !whole {
            lines.truncate(WORDS_ROWS);
        }
        let mut rows = after(sign, lines);
        if folds {
            let row = pen.row().gap(INSIDE);
            let stop = Stop::Words(entry.to_string());
            let link = theme.tone(Tone::Accent);
            let row = if whole {
                row.stop(stop, "Show less", link)
            } else {
                let more = pen.clean(&format!(" · {left} more lines"));
                row.stop(stop, "Show it whole", link)
                    .say(more, theme.muted())
            };
            rows.push(self.pen.end(row));
        }
        rows
    }

    /// What is said under the words of a person.
    fn under(&self, says: &str) -> Vec<Row> {
        indented(INSIDE, self.pen.narrower(INSIDE).muted(says))
    }

    fn request(
        &self,
        entry: &str,
        text: &str,
        follows: Option<&RunFollows>,
        whole: bool,
    ) -> Vec<Piece> {
        let theme = self.pen.theme;
        let mut rows = self.words(entry, text, whole);
        if let Some(follows) = follows {
            let mut says = follows_say(follows).into_iter();
            let mut row = self.pen.row().gap(INSIDE);
            if let Some(run) = says.next() {
                let stop = Stop::OtherRun(follows.run.clone());
                row = row.stop(stop, self.pen.clean(&run), theme.tone(Tone::Accent));
            }
            for more in says {
                row = row.say(self.pen.clean(&format!(" · {more}")), theme.muted());
            }
            rows.push(self.pen.end(row));
        }
        vec![Piece::new(PieceId::Entry(entry.to_string()), rows).counted()]
    }

    fn outgoing(&self) -> Vec<(Ticket, Piece)> {
        let theme = self.pen.theme;
        let messages = self.screen.window.outgoing().into_iter();
        let pieces = messages.map(|message| {
            let mut rows = self.words("", &message.text, true);
            let bad = matches!(message.state, MessageState::NotSent { .. });
            let tone = if bad { Tone::Danger } else { Tone::Muted };
            let pen = self.pen.narrower(INSIDE);
            rows.extend(indented(INSIDE, pen.prose(&message.says, theme.tone(tone))));
            let mut acts = self.pen.row().gap(INSIDE);
            let link = theme.tone(Tone::Accent);
            if message.sends_again {
                let stop = Stop::SendAgain(message.ticket);
                acts = acts.stop(stop, SEND_AGAIN, link).gap(INSIDE);
            }
            if bad {
                acts = acts.stop(Stop::TakeBack(message.ticket), TAKE_BACK, link);
            }
            if bad || message.sends_again {
                rows.push(self.pen.end(acts));
            }
            let id = PieceId::part("outgoing", message.ticket.to_string());
            (message.ticket, Piece::new(id, rows))
        });
        pieces.collect()
    }

    // The work.

    /// The one line of a step: how it goes, its name, what came of it, what it cost and how long
    /// it took.
    fn step_line(&self, entry: &ThreadEntry, open: bool) -> Piece {
        let theme = self.pen.theme;
        let mut rows = Vec::new();
        if let ThreadEntryBody::Step {
            label,
            by,
            state,
            summary,
            model_changed,
            ..
        } = &entry.body
        {
            let by = by.as_deref().unwrap_or_default();
            let says = match (open, by, summary.as_str()) {
                (true, "", says) | (false, says, "") | (true, says, _) | (false, _, says) => says,
            };
            let (sign, tone) = mark_of(*state);
            let left = (self.pen.row())
                .say(theme.node_glyph(sign), theme.tone(tone))
                .gap(1)
                .stop(
                    Stop::Step(entry.id.clone()),
                    self.pen.clean(label),
                    theme.primary(),
                )
                .gap(1)
                .all(self.pen.line(says, theme.muted()));
            let mut right = self.pen.row();
            // Where the row says who works in it, it says both models.
            if *model_changed && !open && !summary.is_empty() {
                right = right.say(theme.relay_glyph(), theme.muted()).gap(1);
            }
            let right = right.then(self.amount_and_time(entry));
            let right = right.say(self.fold_sign(open), theme.muted());
            rows.push(self.pen.between(left, right));
        }
        Piece::new(PieceId::Entry(entry.id.clone()), rows).counted()
    }

    /// What a step cost and how long it took, each under those of the other steps.
    fn amount_and_time(&self, entry: &ThreadEntry) -> RowInk {
        let theme = self.pen.theme;
        let amount = step_amount(self.screen, entry, self.pen);
        let took = step_took(self.screen, entry).unwrap_or_default();
        let StepColumns {
            amount: amounts,
            time: times,
        } = self.columns;
        let mut row = self.pen.row();
        if !amount.is_empty() {
            let before = amounts.saturating_sub(usage::cells(&amount));
            row = row.gap(before).all(amount).gap(SIDES_GAP);
        }
        if row.used > 0 || !took.is_empty() {
            let before = times.saturating_sub(display_width(&took));
            row = row.gap(before).say(took, theme.muted()).gap(1);
        }
        row
    }

    fn time(&self, took: Option<i64>) -> RowInk {
        let took = took.and_then(|took| u64::try_from(took).ok());
        let row = self.pen.row();
        match took {
            Some(took) => row.say(span(took), self.pen.theme.muted()).gap(1),
            None => row,
        }
    }

    const fn fold_sign(&self, open: bool) -> &'static str {
        if open {
            self.pen.theme.closes_glyph()
        } else {
            self.pen.theme.opens_glyph()
        }
    }

    fn open_step(&self, entry: &ThreadEntry, memo: &mut Memo) -> Vec<Arc<Piece>> {
        let mut pieces = vec![Arc::new(self.step_line(entry, true))];
        let ThreadEntryBody::Step {
            node,
            visit,
            does,
            state,
            sessions,
            output,
            findings,
            why,
            ..
        } = &entry.body
        else {
            return pieces;
        };
        let theme = self.pen.theme;
        let pen = self.pen.narrower(INSIDE);
        let marked = |state: StepState, says: &str| {
            let (sign, tone) = mark_of(state);
            let sign = format!("{} ", theme.node_glyph(sign));
            let sign = ratatui::text::Span::styled(sign, theme.tone(tone));
            shifted(after(sign, pen.narrower(INSIDE).muted(says)))
        };
        let mut add = |name: String, rows: Vec<Row>| {
            pieces.push(Arc::new(Piece::new(PieceId::part(&entry.id, name), rows)));
        };

        let attempts = (self.screen.window.run())
            .map(|run| earlier_attempts(run, node, *visit, *state))
            .unwrap_or_default();
        for (at, says) in attempts.iter().enumerate() {
            add(format!("attempt {at}"), marked(StepState::Failed, says));
        }
        for (at, session) in sessions.iter().enumerate() {
            let last = at + 1 == sessions.len();
            let working = *state == StepState::Working && last;
            self.talk(&entry.id, sessions, session, working, memo, &mut pieces);
        }
        let mut add = |name: &str, rows: Vec<Row>| {
            pieces.push(Arc::new(Piece::new(PieceId::part(&entry.id, name), rows)));
        };
        if let Some(output) = output.as_deref().filter(|output| !output.trim().is_empty()) {
            add(
                "output",
                indented(INSIDE, pen.verbatim(output, theme.body())),
            );
        }
        for finding in findings {
            let rows = shifted(finding_rows(pen, &entry.id, finding));
            add(&format!("finding {}", finding.id), rows);
        }
        if sessions.is_empty() && output.is_none() && findings.is_empty() {
            let says = pen.muted(empty_says(*does, *state));
            add("nothing", indented(INSIDE, says));
        }
        if let Some(why) = why {
            add("why", marked(*state, why));
        }
        pieces
    }

    /// What one session said and did, oldest first, and what it is at while it works. `row` has
    /// the sessions that `entry` shows one after the other.
    fn talk(
        &self,
        entry: &str,
        row: &[SessionId],
        session: &SessionId,
        working: bool,
        memo: &mut Memo,
        pieces: &mut Vec<Arc<Piece>>,
    ) {
        let theme = self.pen.theme;
        let pen = self.pen.narrower(INSIDE);
        let window = &self.screen.window;
        let part = |name: &str| PieceId::part(entry, format!("{name} {session}"));
        if window.goes_further_back(session) {
            let stop = Stop::FurtherBack(session.clone());
            let words = "Show what it said before";
            let row = pen
                .row()
                .gap(INSIDE)
                .stop(stop, words, theme.tone(Tone::Accent));
            pieces.push(Arc::new(Piece::new(
                part("before"),
                vec![self.pen.end(row)],
            )));
        }
        if let Some(problem) = window.voice_problem(session) {
            let lines = pen.prose(&problem, theme.tone(Tone::Danger));
            pieces.push(Arc::new(Piece::new(
                part("problem"),
                indented(INSIDE, lines),
            )));
        }
        let talk = window.talk(row, session);
        let last = talk.len();
        for (at, line) in talk.iter().enumerate() {
            let at_work = working && at + 1 == last;
            let (id, how) = match line {
                TalkLine::Relay(relay, _) => {
                    let at = RelayAt::of(relay, entry);
                    let open = self.screen.is_open(&Fold::Relay(at.clone()), false);
                    let counts = working;
                    (PieceId::Relay(at), How::Relay { counts, open })
                }
                TalkLine::Said { said, .. } => {
                    self.how_said(entry, session, said, working, at_work)
                }
            };
            let paint = || {
                let painted = match line {
                    TalkLine::Relay(relay, _) => self.relay(pen, relay, entry),
                    TalkLine::Said { said, by, along } => {
                        let said = match said {
                            Said::Prose { text, .. } => signed(pen, text.trim(), by.as_deref()),
                            Said::Output { text, .. } => rows(pen.verbatim(text, theme.muted())),
                            Said::Tools(group) => self.tools(pen, session, group, at_work),
                        };
                        self.along(along.is_some(), said)
                    }
                };
                let piece = Piece::new(id.clone(), painted);
                vec![if working { piece.counted() } else { piece }]
            };
            let painted = memo.talk(id.clone(), line, how, paint);
            pieces.extend(painted.iter().cloned());
        }
        let line = working.then(|| window.live_line(session, self.screen.now));
        if let Some(line) = line.flatten() {
            let left = (pen.row())
                .say(theme.sep(), theme.tone(Tone::Accent))
                .gap(1)
                .say(pen.clean(line.says()), theme.body());
            let right = pen.row().say(pen.clean(&line.beat), theme.muted());
            let along = talk.last().and_then(TalkLine::along);
            let is_another = along == Some(Along::GoesOn);
            let rows = self.along(is_another, vec![pen.between(left, right)]);
            pieces.push(Arc::new(Piece::new(part("live"), rows)));
        }
    }

    /// What a session said or is at, with the line of another model at its side when it `is` one.
    fn along(&self, is: bool, said: Vec<Row>) -> Vec<Row> {
        let theme = self.pen.theme;
        if is {
            beside(&side(theme.along_glyph(), theme.muted()), said)
        } else {
            shifted(said)
        }
    }

    /// The piece of something `session` said in `entry`, and what decides how it looks.
    fn how_said(
        &self,
        entry: &str,
        session: &SessionId,
        said: &Said,
        counts: bool,
        at_work: bool,
    ) -> (PieceId, How) {
        let (seq, how) = match said {
            Said::Prose { seq, .. } | Said::Output { seq, .. } => (*seq, How::Words { counts }),
            Said::Tools(group) => {
                let (open, calls) = self.opened(session, group);
                let first = group.calls.first().map_or(0, |row| row.call.id);
                let how = How::Tools {
                    counts,
                    at_work,
                    open,
                    calls,
                };
                (first, how)
            }
        };
        let id = PieceId::Said {
            entry: entry.to_string(),
            session: session.clone(),
            seq,
        };
        (id, how)
    }

    /// The line where another model comes in. Open, it says why, and offers who takes over the
    /// next time to a person who can choose it.
    fn relay(&self, pen: Pen<'_>, relay: &Relay, entry: &str) -> Vec<Row> {
        let theme = pen.theme;
        let at = RelayAt::of(relay, entry);
        let open = self.screen.is_open(&Fold::Relay(at.clone()), false);
        let sign = Span::styled(self.fold_sign(open), theme.muted());
        let figure = explained(&relay.figure, sign, pen.cells, Inks::of(theme), theme);
        let mut painted = rows(figure);
        if let Some(first) = painted.first_mut() {
            *first = pressing(Stop::Relay(at.clone()), std::mem::take(first));
        }
        if open {
            painted.extend(rows(pen.muted(&relay.sentence)));
            painted.extend(relay.list_of.clone().map(|runner| {
                let stop = Stop::TakesOver { at, runner };
                let link = theme.tone(Tone::Accent);
                pen.end(pen.row().stop(stop, CHOOSE_WHO_TAKES_OVER, link))
            }));
        }
        let under = painted.split_off(1.min(painted.len()));
        let mut painted = beside(&side(theme.relay_glyph(), theme.primary()), painted);
        painted.extend(beside(&side(theme.along_glyph(), theme.muted()), under));
        painted
    }

    /// What is open of a group of tool calls: the group, and each call.
    fn opened(&self, session: &SessionId, group: &ToolGroup) -> (bool, Vec<u64>) {
        let first = group.calls.first().map_or(0, |row| row.call.id);
        let fold = Fold::Tools(session.clone(), first);
        let calls = group.calls.iter().map(|row| row.call.id).filter(|call| {
            self.screen
                .is_open(&Fold::Call(session.clone(), *call), false)
        });
        (
            self.screen.is_open(&fold, !group.rests_folded()),
            calls.collect(),
        )
    }

    /// The calls between two things a session said. A failed one always shows.
    fn tools(
        &self,
        pen: Pen<'_>,
        session: &SessionId,
        group: &ToolGroup,
        at_work: bool,
    ) -> Vec<Row> {
        let theme = pen.theme;
        let (open, opened) = self.opened(session, group);
        let summary = group.summary();
        let mut painted = Vec::new();
        let mut pen = pen;
        if let Some(summary) = &summary {
            let first = group.calls.first().map_or(0, |row| row.call.id);
            let stop = Stop::Tools(session.clone(), first);
            let left = (pen.row())
                .say(theme.sep(), theme.muted())
                .gap(1)
                .stop(stop, pen.clean(summary), theme.muted())
                .gap(1)
                .say(self.fold_sign(open), theme.muted());
            painted.push(pen.end(left));
            pen = pen.narrower(INSIDE);
        }
        if summary.is_some() && !open {
            return painted;
        }
        for call in &group.calls {
            // The live line says what it runs.
            if at_work && call.status == CallStatus::Running && !opened.contains(&call.call.id) {
                continue;
            }
            let rows = self.call(pen, session, call, opened.contains(&call.call.id));
            painted.extend(if summary.is_some() {
                shifted(rows)
            } else {
                rows
            });
        }
        painted
    }

    fn call(&self, pen: Pen<'_>, session: &SessionId, row: &ToolRow, open: bool) -> Vec<Row> {
        let theme = pen.theme;
        let (sign, tone) = match row.status {
            CallStatus::Finished => ("done", Tone::Muted),
            CallStatus::Failed => ("failed", Tone::Danger),
            CallStatus::Running => ("running", Tone::Accent),
            CallStatus::Incomplete => ("stopped", Tone::Muted),
        };
        let mut left = (pen.row())
            .say(theme.node_glyph(sign), theme.tone(tone))
            .gap(1)
            .stop(
                Stop::Call(session.clone(), row.call.id),
                pen.clean(&row.call.name),
                theme.body(),
            );
        if !row.about.is_empty() {
            left = left.gap(1).say(pen.clean(&row.about), theme.muted());
        }
        let right = pen.row().say(pen.clean(&row.says()), theme.muted());
        let mut painted = vec![pen.between(left, right)];
        let inside = pen.narrower(INSIDE);
        if open {
            // Its name is in its row.
            let facts = row.facts().into_iter().filter(|(name, _)| *name != "Tool");
            let facts: Vec<String> = facts
                .map(|(name, value)| format!("{name}\n{value}"))
                .collect();
            let facts = facts.join("\n\n");
            painted.extend(indented(INSIDE, inside.verbatim(&facts, theme.muted())));
        } else if row.status == CallStatus::Failed {
            let result = row.call.result.as_deref().unwrap_or_default().trim();
            if let Some(why) = result.lines().next() {
                painted.extend(indented(
                    INSIDE,
                    inside.prose(why, theme.tone(Tone::Danger)),
                ));
            }
        }
        painted
    }

    // The cards.

    fn plan(&self, entry: &ThreadEntry) -> Vec<Piece> {
        let ThreadEntryBody::Plan {
            round,
            standing,
            decision,
            headline,
            summary,
            tasks,
            choices,
            ..
        } = &entry.body
        else {
            return Vec::new();
        };
        let id = &entry.id;
        let theme = self.pen.theme;
        let title = plan_says(*standing, *round);
        if *standing == PlanStanding::Replaced {
            return vec![self.fact(id, "", &title, FactTone::Neutral)];
        }
        let mut pieces = Vec::new();
        let left = self.pen.row().say(title, theme.primary()).gap(1);
        let headline = self.pen.clean(headline);
        let left = match decision.as_ref().filter(|_| *round > 1) {
            Some(decision) => {
                let stop = Stop::RoundBefore(decision.clone());
                left.stop(stop, headline, theme.tone(Tone::Accent))
            }
            None => left.say(headline, theme.muted()),
        };
        let mut head = vec![self.pen.end(left)];
        head.extend(rows(self.pen.body(summary)));
        pieces.push(Piece::new(PieceId::Entry(id.clone()), head).counted());
        for (at, task) in tasks.iter().enumerate() {
            let name = PieceId::part(id, format!("task {}", task.id));
            pieces.push(Piece::new(name, self.task(id, at + 1, task)));
        }
        if !choices.is_empty() {
            let title = vec![
                Row::default(),
                self.pen
                    .end(self.pen.row().say("Choices made for you", theme.primary())),
            ];
            pieces.push(Piece::new(PieceId::part(id, "choices"), title));
        }
        for choice in choices {
            let name = PieceId::part(id, format!("choice {}", choice.id));
            pieces.push(Piece::new(name, self.choice(id, choice)));
        }
        if let Some(rest) = self.rest_of_the_plan(id) {
            let row = self.pen.row().gap(NUMBERED).stop(
                Stop::RestOfPlan(id.clone()),
                self.pen.clean(&rest),
                theme.muted(),
            );
            let rows = vec![Row::default(), self.pen.end(row)];
            pieces.push(Piece::new(PieceId::part(id, "rest"), rows));
        }
        pieces
    }

    fn task(&self, entry: &str, number: usize, task: &ThreadTask) -> Vec<Row> {
        let theme = self.pen.theme;
        let mark = |sign: &str, tone| (theme.node_glyph(sign).to_string(), tone);
        let (sign, tone) = match task.state {
            ThreadTaskState::Proposed => (number.to_string(), Tone::Muted),
            ThreadTaskState::Waiting => mark("waits", Tone::Muted),
            ThreadTaskState::Working => mark("running", Tone::Accent),
            ThreadTaskState::Done => mark("done", Tone::Success),
            ThreadTaskState::Failed => mark("failed", Tone::Danger),
        };
        let stop = Stop::Task {
            entry: entry.to_string(),
            task: task.id.clone(),
        };
        let gap = NUMBERED.saturating_sub(sign.chars().count()).max(1);
        let left = (self.pen.row()).say(sign, theme.tone(tone)).gap(gap).stop(
            stop,
            self.pen.clean(&task.title),
            theme.body(),
        );
        let works = task.by.as_deref();
        let works = works.filter(|_| task.state == ThreadTaskState::Working);
        let works = works.map(|by| self.pen.clean(by));
        // Who builds it goes under a title that it would cut.
        let room = self.pen.cells.saturating_sub(left.used + SIDES_GAP);
        let (beside, under) = match works {
            Some(by) if display_width(&by) > room => (None, by),
            by => (by, String::new()),
        };
        let at = task.commit.as_deref().map(short_commit).or(beside);
        let right = match (at, &task.change) {
            (Some(at), _) => self.pen.row().say(at, theme.muted()),
            (None, Some(_)) => self.pen.row().say("changed", theme.changed()),
            (None, None) => self.pen.row(),
        };
        let mut painted = vec![self.pen.between(left, right)];
        // `changed` stands where the eye goes for what is new, and the rest of it reads after.
        let covers = task.change.as_ref().filter(|change| *change != "changed");
        let paths = task.paths.join(", ");
        let facts = [under.as_str(), &paths, task.proof.words()];
        let facts = facts.into_iter().chain(covers.map(String::as_str));
        let facts: Vec<&str> = facts.filter(|fact| !fact.is_empty()).collect();
        let pen = self.pen.narrower(NUMBERED);
        painted.extend(indented(NUMBERED, pen.muted(&facts.join(" · "))));
        painted
    }

    fn choice(&self, entry: &str, choice: &yunta_domain::document::PlanChoice) -> Vec<Row> {
        let theme = self.pen.theme;
        let pen = self.pen.narrower(NUMBERED);
        let fold = Fold::Choice(entry.to_string(), choice.id.clone());
        let open = self.screen.is_open(&fold, false);
        let mut painted = indented(NUMBERED, pen.muted(&choice.question));
        let stop = Stop::Choice {
            entry: entry.to_string(),
            choice: choice.id.clone(),
        };
        let left = self.pen.row().gap(NUMBERED);
        let left = left.stop(stop, pen.clean(&choice.choice), theme.body());
        let right = self.pen.row().say(self.fold_sign(open), theme.muted());
        painted.push(self.pen.between(left, right));
        let part = yunta_domain::document::Part::Choice {
            id: choice.id.clone(),
        };
        if open {
            painted.extend(indented(NUMBERED, choice_words(pen, choice)));
        }
        painted.extend(shifted_by(
            NUMBERED,
            notes_on(self.screen, pen, &part, None),
        ));
        if open {
            let link = theme.tone(Tone::Accent);
            let mut acts = self.pen.row().gap(NUMBERED);
            if let Some(words) = self.quotes(entry, choice) {
                let quote = Stop::QuoteChoice {
                    entry: entry.to_string(),
                    choice: choice.id.clone(),
                };
                acts = acts.stop(quote, words, link).gap(INSIDE);
            }
            let ask = Stop::AskChoice {
                entry: entry.to_string(),
                choice: choice.id.clone(),
            };
            painted.push(self.pen.end(acts.stop(ask, "Ask about this", link)));
        }
        painted
    }

    /// The last row of a plan's card, once the plan is here.
    fn rest_of_the_plan(&self, entry: &str) -> Option<String> {
        let document = self.screen.document_of(entry)?;
        let read = self.screen.reads.plan(&document)?;
        // Every plan can be read whole, which is where a person says something about all of it.
        Some(rest_says(&read.plan).unwrap_or_else(|| "The whole plan".to_string()))
    }

    fn quotes(&self, entry: &str, choice: &PlanChoice) -> Option<String> {
        let quoted = self.screen.quoted_choice(entry, &choice.id)?;
        Some(self.screen.window.quoting()?.words(&quoted))
    }

    fn checks(&self, entry: &ThreadEntry) -> Vec<Piece> {
        let ThreadEntryBody::Checks {
            label,
            state,
            passed,
            attempt,
            failures,
            ..
        } = &entry.body
        else {
            return Vec::new();
        };
        let id = &entry.id;
        let theme = self.pen.theme;
        let says = checks_say(label, *state, *passed);
        let rest = says.strip_prefix(label.as_str()).unwrap_or_default();
        match state {
            ChecksState::Passed => vec![self.fact(id, label, rest, FactTone::Good)],
            ChecksState::Working => {
                let took = self.screen.now.as_millis() - entry.at.as_millis();
                let left = (self.pen.row())
                    .say(theme.node_glyph("running"), theme.tone(Tone::Accent))
                    .gap(1)
                    .say(self.pen.clean(label), theme.primary())
                    .say(self.pen.clean(rest), theme.muted());
                let row = self.pen.between(left, self.time(Some(took)));
                vec![Piece::new(PieceId::Entry(id.clone()), vec![row]).counted()]
            }
            ChecksState::Failed => self.failed_checks(id, &says, *attempt, failures),
        }
    }

    fn failed_checks(
        &self,
        id: &str,
        says: &str,
        attempt: u32,
        failures: &[CheckFailure],
    ) -> Vec<Piece> {
        let theme = self.pen.theme;
        let how = |failure: &CheckFailure| failure_says(failure, attempt);
        let head = self
            .pen
            .row()
            .say(self.pen.clean(says), theme.tone(Tone::Danger));
        let head = match failures {
            // The title names the only one already.
            [only] if says.starts_with(only.name.as_str()) => {
                head.gap(1).say(self.pen.clean(&how(only)), theme.muted())
            }
            [only] => {
                let named = format!("{} {}", only.name, how(only));
                head.gap(1).say(self.pen.clean(&named), theme.muted())
            }
            _ => head,
        };
        let title = Piece::new(PieceId::Entry(id.to_string()), vec![self.pen.end(head)]);
        let mut pieces = vec![title.counted()];
        // What several printed stands under the name of each.
        let inside = if failures.len() > 1 { INSIDE } else { 0 };
        for failure in failures {
            let mut painted = Vec::new();
            if failures.len() > 1 {
                let name = self
                    .pen
                    .row()
                    .say(self.pen.clean(&failure.name), theme.primary());
                let name = name
                    .gap(1)
                    .say(self.pen.clean(&how(failure)), theme.muted());
                painted.push(self.pen.end(name));
            }
            let pen = self.pen.narrower(inside);
            let printed = if failure.output.trim().is_empty() {
                pen.muted(PRINTED_NOTHING)
            } else {
                pen.verbatim(&failure.output, theme.body())
            };
            painted.extend(indented(inside, printed));
            let name = PieceId::part(id, format!("check {}", failure.name));
            pieces.push(Piece::new(name, painted));
        }
        pieces
    }

    // What is asked and answered.

    /// A decision that is over: its line, or the words the person wrote with their answer.
    fn decided(&self, entry: &ThreadEntry) -> Vec<Piece> {
        let ThreadEntryBody::Decision { state, .. } = &entry.body else {
            return Vec::new();
        };
        let says = decision_says(state).unwrap_or_default();
        let DecisionState::Answered {
            answer,
            text,
            notes,
            ..
        } = state
        else {
            return vec![self.fact(&entry.id, "", &says, FactTone::Neutral)];
        };
        if text.is_none() && notes.is_empty() {
            let rest = says.strip_prefix(answer.as_str()).unwrap_or(&says);
            return vec![self.fact(&entry.id, answer, rest, FactTone::Good)];
        }
        let mut painted = Vec::new();
        for note in notes {
            painted.extend(self.under(&note.place));
            painted.extend(self.words("", &note.text, true));
        }
        if let Some(text) = text {
            painted.extend(self.words("", text, true));
        }
        painted.extend(self.under(&says));
        vec![Piece::new(PieceId::Entry(entry.id.clone()), painted).counted()]
    }

    fn open_decision(&self, entry: &ThreadEntry) -> Vec<Piece> {
        let ThreadEntryBody::Decision { decision, .. } = &entry.body else {
            return Vec::new();
        };
        let theme = self.pen.theme;
        let id = PieceId::Entry(entry.id.clone());
        let mut pieces = Vec::new();
        let window = &self.screen.window;
        let mut waiting = window.waiting().into_iter();
        if let Some(waits) = waiting.find(|waits| waits.decision == *decision) {
            let sign = format!("{} ", theme.node_glyph("waiting"));
            let sign = ratatui::text::Span::styled(sign, theme.tone(Tone::Warning));
            let pen = self.pen.narrower(INSIDE);
            let mut painted = after(sign, pen.bold(&waits.question));
            painted.extend(indented(INSIDE, pen.muted(&waits.detail)));
            if let Some(caution) = &waits.caution {
                painted.extend(indented(
                    INSIDE,
                    pen.prose(caution, theme.tone(Tone::Warning)),
                ));
            }
            if waits.answerable {
                let stop = Stop::Answer(waits.decision);
                let [starts, ends] = theme.button_frame();
                let answer = format!("{starts}{ANSWER}{ends}");
                let row = self.pen.row().gap(INSIDE);
                painted.push(self.pen.end(row.stop(stop, answer, theme.button(false))));
            }
            pieces.push(Piece::new(id.clone(), painted).counted());
        }
        if let Some(card) = window.questions(decision) {
            let title = (self.pen.row())
                .say("Questions", theme.primary())
                .gap(1)
                .say(self.pen.clean(&card.answered), theme.muted());
            let id = if pieces.is_empty() {
                id
            } else {
                PieceId::part(&entry.id, "questions")
            };
            pieces.push(Piece::new(id, vec![self.pen.end(title)]).counted());
            pieces.extend(self.questions(entry, &card));
        }
        let recovery = recovery_says(&entry.body).join("\n");
        if !recovery.is_empty() {
            let says = rows(self.pen.muted(&recovery));
            pieces.push(Piece::new(PieceId::part(&entry.id, "recovery"), says));
        }
        pieces
    }

    fn questions(&self, entry: &ThreadEntry, card: &QuestionsCard) -> Vec<Piece> {
        let rows = card.rows.iter().map(|row| {
            let name = PieceId::part(&entry.id, format!("question {}", row.id));
            self.question(name, &card.decision, row)
        });
        rows.collect()
    }

    fn question(&self, name: PieceId, decision: &DecisionId, row: &QuestionRow) -> Piece {
        let theme = self.pen.theme;
        let pen = self.pen.narrower(INSIDE);
        let mut painted = rows(self.pen.body(&row.text));
        painted.extend(indented(INSIDE, pen.muted(row.says)));
        let values: Vec<(String, String)> = match &row.control {
            QuestionControl::Text => {
                return self.written_answer(name, decision, row, painted);
            }
            QuestionControl::Choice(values) => values
                .iter()
                .map(|value| (value.clone(), value.clone()))
                .collect(),
            QuestionControl::YesOrNo => [("true", "Yes"), ("false", "No")]
                .map(|(value, label)| (value.to_string(), label.to_string()))
                .into(),
        };
        let mut line = self.pen.row().gap(INSIDE);
        for (value, label) in values {
            // An answer reads by its words: yes or no goes to the daemon by another name.
            let in_force = row.answer == label;
            let sign = if in_force {
                theme.in_force_glyph()
            } else {
                " "
            };
            let words = format!("({sign}) {}", pen.clean(&label));
            let cells = crate::geometry::display_width(&words);
            if line.used > INSIDE && line.used + cells > self.pen.cells {
                painted.push(self.pen.end(std::mem::take(&mut line)));
                line = line.gap(INSIDE);
            }
            let stop = Stop::Value {
                decision: decision.clone(),
                question: row.id.clone(),
                value,
                chosen: in_force && !row.is_assumed(),
            };
            let style = if in_force {
                theme.primary()
            } else {
                theme.body()
            };
            line = line.stop(stop, words, style).gap(INSIDE);
        }
        painted.push(self.pen.end(line));
        Piece::new(name, painted)
    }

    /// The answer a person writes, with the cursor while they do.
    fn written_answer(
        &self,
        name: PieceId,
        decision: &DecisionId,
        row: &QuestionRow,
        mut painted: Vec<Row>,
    ) -> Piece {
        let theme = self.pen.theme;
        let sign = format!("{} ", theme.said_glyph());
        let before = INSIDE + crate::geometry::display_width(&sign);
        let width = self.pen.cells.saturating_sub(before).max(1);
        let stop = Stop::Question {
            decision: decision.clone(),
            question: row.id.clone(),
        };
        let writes = self.screen.field().as_ref() == Some(&stop);
        let held = crate::intent::TextEditBuffer::from_text(row.answer.as_str());
        let text = if writes {
            &self.screen.texts.answer
        } else {
            &held
        };
        let written = written_text(text, "Not answered", width, ANSWER_ROWS, theme);
        let from = painted.len();
        for (at, line) in written.lines.into_iter().enumerate() {
            let sign = if at == 0 { sign.as_str() } else { "  " };
            let row = self.pen.row().gap(INSIDE).say(sign, theme.muted());
            let row = row.all(line.spans);
            let row = self.pen.end(row);
            painted.push(if at == 0 {
                pressing(stop.clone(), row)
            } else {
                row
            });
        }
        let (line, cell) = written.cursor;
        Piece {
            cursor: writes.then_some((from + line, before + cell)),
            ..Piece::new(name, painted)
        }
    }

    // What came of it.

    fn changes(&self, id: &str, files: &[ChangedFile], whole: bool) -> Vec<Piece> {
        let theme = self.pen.theme;
        let (added, removed) = lines_changed(files);
        let title = (self.pen.row())
            .say("Changes", theme.primary())
            .gap(1)
            .say(files_say(files), theme.muted())
            .gap(1)
            .say(theme.sep(), theme.muted())
            .gap(1)
            .then(counts(self.pen, added, removed));
        let entry = PieceId::Entry(id.to_string());
        let mut pieces = vec![Piece::new(entry, vec![self.pen.end(title)]).counted()];
        // The row that offers the rest has to spare more than itself.
        let folds = files.len() > FILES_SHOWN + 1;
        let shown = if folds && !whole {
            FILES_SHOWN
        } else {
            files.len()
        };
        for file in files.iter().take(shown) {
            let stop = Stop::File {
                entry: id.to_string(),
                path: file.path.clone(),
            };
            let sign = format!("{:NUMBERED$}", theme.words("±"));
            let left = self.pen.row().say(sign, theme.muted());
            let left = left.stop(stop, self.pen.clean(&file.path), theme.body());
            let mut painted = vec![self
                .pen
                .between(left, counts(self.pen, file.added, file.removed))];
            if let Some(before) = &file.previous_path {
                let pen = self.pen.narrower(NUMBERED);
                painted.extend(indented(NUMBERED, pen.muted(&moved_says(before))));
            }
            let name = PieceId::part(id, format!("file {}", file.path));
            pieces.push(Piece::new(name, painted));
        }
        if folds {
            let words = if whole {
                "Show fewer".to_string()
            } else {
                format!("{} more files", files.len() - shown)
            };
            let row = self.pen.row().gap(NUMBERED);
            let stop = Stop::Files(id.to_string());
            let row = row.stop(stop, words, theme.tone(Tone::Accent));
            pieces.push(Piece::new(
                PieceId::part(id, "files"),
                vec![self.pen.end(row)],
            ));
        }
        pieces
    }

    /// One line of the run: `name` in bold, and what it says after.
    fn fact(&self, id: &str, name: &str, text: &str, tone: FactTone) -> Piece {
        let theme = self.pen.theme;
        let (sign, tone) = match tone {
            FactTone::Neutral => (theme.sep(), Tone::Muted),
            FactTone::Good => (theme.node_glyph("done"), Tone::Success),
            FactTone::Bad => (theme.node_glyph("failed"), Tone::Danger),
        };
        let sign = ratatui::text::Span::styled(format!("{sign} "), theme.tone(tone));
        let mut words = self.pen.line(name, theme.primary());
        words.extend(self.pen.line(text, theme.muted()));
        let cells = self.pen.cells.saturating_sub(sign.width());
        let painted = after(sign, flow(words, cells, 0));
        Piece::new(PieceId::Entry(id.to_string()), painted).counted()
    }

    fn outcome(&self, entry: &ThreadEntry) -> Vec<Piece> {
        let ThreadEntryBody::Outcome {
            headline,
            pull_request,
            receipt,
            ..
        } = &entry.body
        else {
            return Vec::new();
        };
        let theme = self.pen.theme;
        let link = theme.tone(Tone::Accent);
        let mut left = self
            .pen
            .row()
            .say(self.pen.clean(headline), theme.primary());
        if let Some(opened) = pull_request {
            left = left.gap(1).say(opened_says(opened), theme.muted());
        }
        let right = match receipt {
            Some(_) => self.pen.row().stop(Stop::Receipt, "Receipt", link),
            None => self.pen.row(),
        };
        let mut painted = vec![self.pen.between(left, right)];
        for (name, value) in outcome_rows(&entry.body) {
            let pen = self.pen.narrower(OUTCOME_NAMES);
            let address = (pull_request.as_ref())
                .filter(|_| name == "Pull request")
                .map(|opened| self.pen.clean(&opened.url));
            let mut value = match name {
                // Whole in the record.
                "Commit" => short_commit(&value),
                _ => value,
            };
            // A terminal opens an address only when it is whole in its row.
            let mut under = Vec::new();
            if let Some(address) = address {
                let beside = format!("{value} · {address}");
                if crate::geometry::display_width(&beside) <= pen.cells {
                    value = beside;
                } else {
                    under = self.pen.verbatim(&address, theme.body());
                }
            }
            let name = format!("{name:OUTCOME_NAMES$}");
            let name = ratatui::text::Span::styled(name, theme.muted());
            painted.extend(after(name, pen.body(&value)));
            painted.extend(rows(under));
        }
        vec![Piece::new(PieceId::Entry(entry.id.clone()), painted).counted()]
    }

    fn followed_by(&self, id: &str, run: &RunId) -> Piece {
        let words = followed_says(run);
        let link = self.pen.theme.tone(Tone::Accent);
        let row = (self.pen.row()).stop(Stop::OtherRun(run.clone()), words, link);
        Piece::new(PieceId::Entry(id.to_string()), vec![self.pen.end(row)]).counted()
    }
}

/// How a step goes, in the sign and the color of the rail.
const fn mark_of(state: StepState) -> (&'static str, Tone) {
    match state {
        StepState::Working => ("running", Tone::Accent),
        StepState::Waiting => ("waiting", Tone::Warning),
        StepState::Done => ("done", Tone::Success),
        StepState::Failed => ("failed", Tone::Danger),
        StepState::Stopped => ("stopped", Tone::Muted),
    }
}

/// `+36 −4`, each in its color.
pub(super) fn counts(pen: Pen<'_>, added: usize, removed: usize) -> RowInk {
    let theme = pen.theme;
    pen.row()
        .say(format!("+{added}"), theme.tone(Tone::Success))
        .gap(1)
        .say(pen.clean(&format!("−{removed}")), theme.tone(Tone::Danger))
}

pub(super) const fn severity_tone(severity: FindingSeverity) -> Tone {
    match severity {
        FindingSeverity::Blocking | FindingSeverity::Major => Tone::Danger,
        FindingSeverity::Minor => Tone::Warning,
        FindingSeverity::Note => Tone::Muted,
    }
}

/// What a reviewer found, as a row that opens it, and where it is.
pub(super) fn finding_rows(pen: Pen<'_>, entry: &str, finding: &FindingView) -> Vec<Row> {
    let theme = pen.theme;
    let severity = yunta_render::plan::finding_severity_label(finding.severity);
    let stop = Stop::Finding {
        entry: entry.to_string(),
        finding: finding.id.clone(),
    };
    let left = (pen.row())
        .say(severity, theme.tone(severity_tone(finding.severity)))
        .gap(1)
        .stop(stop, pen.clean(&finding.summary), theme.body());
    let settled = if finding.settled { "settled" } else { "" };
    let right = pen.row().say(settled, theme.muted());
    let mut painted = vec![pen.between(left, right)];
    if let Some(at) = &finding.location {
        painted.extend(indented(INSIDE, pen.narrower(INSIDE).muted(at)));
    }
    painted
}

/// Why an agent chose what it chose for the person, and what it passed over.
pub(super) fn choice_words(
    pen: Pen<'_>,
    choice: &yunta_domain::document::PlanChoice,
) -> Vec<ratatui::text::Line<'static>> {
    let mut lines = pen.body(&choice.why);
    for says in choice_adds(choice) {
        lines.extend(pen.muted(&says));
    }
    lines
}

/// The notes of the person on a place, where the place is shown.
pub(super) fn notes_on(
    screen: &RunScreen,
    pen: Pen<'_>,
    part: &yunta_domain::document::Part,
    line: Option<u32>,
) -> Vec<Row> {
    let theme = pen.theme;
    let mut painted = Vec::new();
    for note in screen.window.notes() {
        let ends = note.passage.map(|passage| passage.end);
        if note.part != *part || ends != line {
            continue;
        }
        let sign = format!("{} ", theme.passage_bar());
        let sign = ratatui::text::Span::styled(sign, theme.tone(Tone::Accent));
        let pen = pen.narrower(sign.width());
        let mut lines = pen.prose(&note.words, theme.tone(Tone::Accent));
        lines.extend(pen.muted(&note.says()));
        for line in lines {
            painted.extend(after(sign.clone(), vec![line]));
        }
    }
    painted
}

fn shifted(rows: Vec<Row>) -> Vec<Row> {
    shifted_by(INSIDE, rows)
}

pub(super) fn shifted_by(by: usize, rows: Vec<Row>) -> Vec<Row> {
    beside(&Span::raw(" ".repeat(by)), rows)
}

/// What stands at the left of a row that is a step further in.
fn side(sign: &str, style: Style) -> Span<'static> {
    Span::styled(format!("{sign:<INSIDE$}"), style)
}

fn beside(side: &Span<'static>, rows: Vec<Row>) -> Vec<Row> {
    let rows = rows.into_iter();
    rows.map(|row| behind(side.clone(), row)).collect()
}

/// The words of an answer, and at the end of them the model that wrote it where the person picked
/// another one.
fn signed(pen: Pen<'_>, text: &str, by: Option<&str>) -> Vec<Row> {
    let mut painted = rows(pen.body(text));
    let Some(by) = by else {
        return painted;
    };
    let theme = pen.theme;
    let name = keep_end(&theme.words(by), pen.cells, theme.ellipsis());
    let name = pen.row().say(name, theme.muted());
    let fits = |last: &mut Row| last.line.width() + SIDES_GAP + name.used <= pen.cells;
    let ends = painted.pop_if(fits).unwrap_or_default();
    painted.push(pen.between(pen.row().all(ends.line.spans), name));
    painted
}
