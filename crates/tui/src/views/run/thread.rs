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

use surco_tokens::Tone;
use yunta_domain::document::{FindingSeverity, PlanChoice};
use yunta_domain::event::{FailureKind, RunFollows};
use yunta_domain::id::{DecisionId, RunId, SessionId};
use yunta_protocol::thread::{
    ChangedFile, CheckFailure, ChecksState, DecisionState, FactTone, PlanStanding, StepDoes,
    StepState, ThreadEntry, ThreadEntryBody, ThreadTask, ThreadTaskState,
};
use yunta_protocol::views::FindingView;
use yunta_render::run_window::{
    checks_say, decision_says, failure_says, files_say, follows_say, lines_changed, message_says,
    outcome_rows, plan_says, span, LineTone, MessageState, QuestionControl, QuestionRow,
    QuestionsCard, Said, Ticket, TonedLine, ToolGroup, ToolRow, ANSWER, SEND_AGAIN, TAKE_BACK,
};
use yunta_render::voice;

use super::super::text_box::written_text;
use super::evidence::short_commit;
use super::pen::{after, flow, indented, pressing, rows, Pen, RowInk};
use crate::geometry::display_width;
use crate::state::run::laid::{How, Memo, Piece, PieceId, Roll, Row, Stop};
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

/// The rows a written answer takes at most: more than that is a note for the box.
const ANSWER_ROWS: usize = 3;

/// The whole thread of `screen`, from its first entry to what is on its way.
pub(super) fn tell(screen: &RunScreen, memo: &mut Memo, pen: Pen<'_>) -> Roll {
    let telling = Telling {
        screen,
        pen,
        failure: unanswered_failure(screen.entries()),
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

/// What one session said and did, for whoever reads about the task it worked on.
pub(super) fn talk(
    screen: &RunScreen,
    memo: &mut Memo,
    pen: Pen<'_>,
    session: &SessionId,
    working: bool,
) -> Vec<Arc<Piece>> {
    let mut pieces = Vec::new();
    let telling = Telling {
        screen,
        pen,
        failure: None,
    };
    telling.talk("evidence", session, working, memo, &mut pieces);
    pieces
}

fn space(id: PieceId) -> Arc<Piece> {
    Arc::new(Piece::new(id, vec![Row::default()]))
}

struct Telling<'a> {
    screen: &'a RunScreen,
    pen: Pen<'a>,
    /// The failure a person has to do something about.
    failure: Option<&'a str>,
}

/// The last failure nobody answered yet. One that was answered is history, and history does not
/// say how to go on.
fn unanswered_failure(entries: &[ThreadEntry]) -> Option<&str> {
    let is_answer = |entry: &&ThreadEntry| match &entry.body {
        ThreadEntryBody::Decision { state, .. } => matches!(state, DecisionState::Answered { .. }),
        _ => false,
    };
    let is_failure = |entry: &&ThreadEntry| match &entry.body {
        ThreadEntryBody::Step { state, .. } => *state == StepState::Failed,
        ThreadEntryBody::Checks { state, .. } => *state == ChecksState::Failed,
        _ => false,
    };
    let since_the_answer = entries.iter().rev().take_while(|entry| !is_answer(entry));
    let failure = since_the_answer.clone().find(is_failure);
    failure.map(|entry| entry.id.as_str())
}

impl Telling<'_> {
    /// Whether an entry ends with how to go on from there.
    fn has_guide(&self, id: &str) -> bool {
        self.failure == Some(id)
    }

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
                    memo.entry(entry, How::Still, paint).to_vec()
                }
            }
            ThreadEntryBody::Plan { choices, .. } => {
                let is_open =
                    |choice: &PlanChoice| open(Fold::Choice(id.clone(), choice.id.clone()));
                let how = How::Plan {
                    choices: choices.iter().map(is_open).collect(),
                    quotes_as: self.screen.writing().map(|writing| writing.quotes_as),
                    rest: self.rest_of_the_plan(id),
                    notes: self.screen.window.notes(),
                };
                memo.entry(entry, how, || self.plan(entry)).to_vec()
            }
            ThreadEntryBody::Checks { state, .. } => {
                if *state == ChecksState::Working {
                    self.checks(entry).into_iter().map(Arc::new).collect()
                } else {
                    let how = How::Failure {
                        has_guide: self.has_guide(id),
                    };
                    memo.entry(entry, how, || self.checks(entry)).to_vec()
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

    /// What the person sent and the thread does not have yet.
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

    /// The one line of a step: how it goes, its name, what came of it and how long it took.
    fn step_line(&self, entry: &ThreadEntry, open: bool) -> Piece {
        let theme = self.pen.theme;
        let mut rows = Vec::new();
        if let ThreadEntryBody::Step {
            label,
            by,
            state,
            summary,
            ended_at,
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
            let took = match (ended_at, state) {
                (Some(ended), _) => Some(ended.as_millis() - entry.at.as_millis()),
                (None, StepState::Working) => {
                    Some(self.screen.now.as_millis() - entry.at.as_millis())
                }
                (None, _) => None,
            };
            let right = self.time(took).say(self.fold_sign(open), theme.muted());
            rows.push(self.pen.between(left, right));
        }
        Piece::new(PieceId::Entry(entry.id.clone()), rows).counted()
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
            ..
        } = &entry.body
        else {
            return pieces;
        };
        let theme = self.pen.theme;
        let pen = self.pen.narrower(INSIDE);
        let mut add = |name: String, rows: Vec<Row>| {
            pieces.push(Arc::new(Piece::new(PieceId::part(&entry.id, name), rows)));
        };

        let run = self.screen.window.run();
        let failures = run.iter().flat_map(|run| &run.failures);
        // A limit stops the step before another attempt starts: it is no attempt.
        let attempts = failures.filter(|failure| failure.kind != FailureKind::Cap);
        let failed = attempts.filter(|failure| failure.node == *node && failure.visit == *visit);
        let mut failed: Vec<_> = failed.collect();
        if *state == StepState::Failed {
            // The last one is the step as its line tells it.
            failed.pop();
        }
        for (at, failure) in failed.iter().enumerate() {
            let exit = failure.exit_code.map(|code| format!(" · exit {code}"));
            let says = format!("Attempt {} failed{}", at + 1, exit.unwrap_or_default());
            let sign = format!("{} ", theme.node_glyph("failed"));
            let sign = ratatui::text::Span::styled(sign, theme.tone(Tone::Danger));
            let lines = pen.narrower(INSIDE).muted(&says);
            add(format!("attempt {at}"), shifted(after(sign, lines)));
        }
        for (at, session) in sessions.iter().enumerate() {
            let last = at + 1 == sessions.len();
            let working = *state == StepState::Working && last;
            self.talk(&entry.id, session, working, memo, &mut pieces);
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
            let says = match (state, does) {
                (StepState::Working, StepDoes::Agent) => "Its agent is starting.",
                (StepState::Working, _) => "Nothing printed yet.",
                (_, StepDoes::Agent) => "Its agent said nothing.",
                _ => "It printed nothing.",
            };
            add("nothing", indented(INSIDE, pen.muted(says)));
        }
        if self.has_guide(&entry.id) {
            add("guide", indented(INSIDE, guide(pen, node.as_str())));
        }
        pieces
    }

    /// What one session said and did, oldest first, and what it is at while it works.
    fn talk(
        &self,
        entry: &str,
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
        let said = window.said(session);
        let last = said.len();
        for (at, said) in said.iter().enumerate() {
            let seq = match said {
                Said::Prose { seq, .. } | Said::Output { seq, .. } => *seq,
                Said::Tools(group) => group.calls.first().map_or(0, |row| row.call.id),
            };
            let id = PieceId::Said {
                entry: entry.to_string(),
                session: session.clone(),
                seq,
            };
            let at_work = working && at + 1 == last;
            let how = match said {
                Said::Tools(group) => {
                    let (open, calls) = self.opened(session, group);
                    How::Tools {
                        counts: working,
                        at_work,
                        open,
                        calls,
                    }
                }
                Said::Prose { .. } | Said::Output { .. } => How::Words { counts: working },
            };
            let paint = || {
                let rows = match said {
                    Said::Prose { text, .. } => indented(INSIDE, pen.body(text.trim())),
                    Said::Output { text, .. } => {
                        indented(INSIDE, pen.verbatim(text, theme.muted()))
                    }
                    Said::Tools(group) => shifted(self.tools(pen, session, group, at_work)),
                };
                let piece = Piece::new(id.clone(), rows);
                vec![if working { piece.counted() } else { piece }]
            };
            let painted = memo.said(id.clone(), said, how, paint);
            pieces.extend(painted.iter().cloned());
        }
        let line = working.then(|| window.live_line(session, self.screen.now));
        if let Some(line) = line.flatten() {
            let does = if line.does.is_empty() {
                "Working"
            } else {
                &line.does
            };
            let left = (pen.row().gap(INSIDE))
                .say(theme.sep(), theme.tone(Tone::Accent))
                .gap(1)
                .say(pen.clean(does), theme.body());
            let right = pen.row().say(pen.clean(&line.beat), theme.muted());
            let rows = vec![self.pen.between(left, right)];
            pieces.push(Arc::new(Piece::new(part("live"), rows)));
        }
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
            if at_work && call.status == "running" && !opened.contains(&call.call.id) {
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
            "finished" => ("done", Tone::Muted),
            "failed" => ("failed", Tone::Danger),
            "running" => ("running", Tone::Accent),
            _ => ("stopped", Tone::Muted),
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
        let status = match row.status {
            "finished" => None,
            "incomplete" => Some("no final status"),
            status => Some(status),
        };
        let ends = [status, row.took.as_deref()];
        let ends: Vec<&str> = ends.into_iter().flatten().collect();
        let right = pen.row().say(pen.clean(&ends.join(" · ")), theme.muted());
        let mut painted = vec![pen.between(left, right)];
        let inside = pen.narrower(INSIDE);
        if open {
            let details = voice::details(&row.call, row.status);
            // Its name is in its row.
            let facts = details.split_once("\n\n").map_or("", |(_, facts)| facts);
            painted.extend(indented(INSIDE, inside.verbatim(facts, theme.muted())));
        } else if row.status == "failed" {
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
        let room = self.pen.cells.saturating_sub(left.used + 2);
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
        let facts = [&under, &paths, &task.proof].into_iter().chain(covers);
        let facts: Vec<&str> = facts
            .map(String::as_str)
            .filter(|fact| !fact.is_empty())
            .collect();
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
            if let Some(writing) = self.screen.writing() {
                let quote = Stop::QuoteChoice {
                    entry: entry.to_string(),
                    choice: choice.id.clone(),
                };
                acts = acts.stop(quote, writing.quotes_as, link).gap(INSIDE);
            }
            let ask = Stop::AskChoice {
                entry: entry.to_string(),
                choice: choice.id.clone(),
            };
            painted.push(self.pen.end(acts.stop(ask, "Ask about this", link)));
        }
        painted
    }

    /// `How it works · 2 risks · 1 left out`, once the plan is here and when it says any of them.
    fn rest_of_the_plan(&self, entry: &str) -> Option<String> {
        let document = self.screen.document_of(entry)?;
        let plan = &self.screen.reads.plan(&document)?.plan;
        let counted = |count: usize, one: &str, many: &str| match count {
            0 => None,
            1 => Some(format!("1 {one}")),
            _ => Some(format!("{count} {many}")),
        };
        let works = plan.design.is_some() || plan.description.is_some();
        let says = [
            works.then(|| "How it works".to_string()),
            counted(plan.risks.len(), "risk", "risks"),
            counted(plan.out_of_scope.len(), "left out", "left out"),
        ];
        let says: Vec<String> = says.into_iter().flatten().collect();
        // Every plan can be read whole, which is where a person says something about all of it.
        Some(if says.is_empty() {
            "The whole plan".to_string()
        } else {
            says.join(" · ")
        })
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
                pen.muted("It printed nothing.")
            } else {
                pen.verbatim(&failure.output, theme.body())
            };
            painted.extend(indented(inside, printed));
            let name = PieceId::part(id, format!("check {}", failure.name));
            pieces.push(Piece::new(name, painted));
        }
        if self.has_guide(id) {
            let guide = rows(guide(self.pen, "the checks"));
            pieces.push(Piece::new(PieceId::part(id, "guide"), guide));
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
        let ThreadEntryBody::Decision {
            decision,
            question,
            detail,
            caution,
            ..
        } = &entry.body
        else {
            return Vec::new();
        };
        let theme = self.pen.theme;
        let id = PieceId::Entry(entry.id.clone());
        let mut pieces = Vec::new();
        let window = &self.screen.window;
        // The box asks the one that is in it.
        if window.decision_in_the_box() != Some(decision) {
            let sign = format!("{} ", theme.node_glyph("waiting"));
            let sign = ratatui::text::Span::styled(sign, theme.tone(Tone::Warning));
            let pen = self.pen.narrower(INSIDE);
            let mut painted = after(sign, pen.bold(question));
            painted.extend(indented(INSIDE, pen.muted(detail)));
            if let Some(caution) = caution {
                painted.extend(indented(
                    INSIDE,
                    pen.prose(caution, theme.tone(Tone::Warning)),
                ));
            }
            let mut waits = window.waiting().into_iter();
            if waits.any(|waits| waits.decision == *decision) {
                let stop = Stop::Answer(decision.clone());
                let [starts, ends] = theme.button_frame();
                let answer = format!("{starts}{ANSWER}{ends}");
                let row = self.pen.row().gap(INSIDE);
                painted.push(self.pen.end(row.stop(stop, answer, theme.button(false))));
            }
            pieces.push(Piece::new(id.clone(), painted).counted());
        }
        if let Some(card) = self.screen.window.questions(decision) {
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
                painted.extend(indented(
                    NUMBERED,
                    pen.muted(&format!("moved from {before}")),
                ));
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
            let number = format!("pull request #{}", opened.number);
            left = left.gap(1).say(number, theme.muted());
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
        let words = format!("Followed by {}", run.short_id());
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
    if !choice.alternatives.is_empty() {
        let passed_over = choice.alternatives.join(" · ");
        lines.extend(pen.muted(&format!("Alternatives considered: {passed_over}")));
    }
    if !choice.answers.is_empty() {
        lines.extend(pen.muted(&format!("Answers {}", choice.answers.join(", "))));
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

/// How to go on after a failure of what a retry runs `again`, and where to try it without spending
/// anything.
fn guide(pen: Pen<'_>, again: &str) -> Vec<ratatui::text::Line<'static>> {
    pen.muted(&format!(
        "A retry runs {again} again on the same commit. To change the code, answer with what \
         should change, or stop the run and start over.\n\
         `yunta practice --failure` practices it in a project of its own, with no provider."
    ))
}

/// `rows` as far in as what is inside a step.
fn shifted(rows: Vec<Row>) -> Vec<Row> {
    shifted_by(INSIDE, rows)
}

pub(super) fn shifted_by(by: usize, rows: Vec<Row>) -> Vec<Row> {
    let rows = rows.into_iter().map(|mut row| {
        row.line
            .spans
            .insert(0, ratatui::text::Span::raw(" ".repeat(by)));
        for spot in &mut row.spots {
            spot.column += by;
        }
        row
    });
    rows.collect()
}
