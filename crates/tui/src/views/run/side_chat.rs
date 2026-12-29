//! The side chat: what a person asks about the run in private, and what was answered.
//!
//! It is the same pane at the right of the thread and over it. Its exchanges scroll; the place a
//! question is about, the text being asked and what it costs stay at the bottom.

use std::sync::Arc;

use surco_tokens::Tone;
use yunta_render::run_window::{ChatCost, ChatRow, ExchangeView, SIDE_CHAT_INTRO};
use yunta_render::usage::surco_bar;

use super::super::text_box::written_text;
use super::super::usage;
use super::pen::{after, indented, rows, Pen};
use super::writing_box::whole_row;
use crate::state::run::laid::{Piece, PieceId, Roll, Row, Stop};
use crate::state::run::RunScreen;

/// The rows of a question that show while a person writes it.
const ASK_ROWS: usize = 3;

/// The cells an answer starts at, under its question.
const INSIDE: usize = 2;

/// The cells of the bar of the day: the pane is narrow, and it stands after its amount.
const DAY_BAR: usize = 10;

/// The side chat before it has a height.
#[derive(Default)]
pub(super) struct Chat {
    pub(super) roll: Roll,
    /// The last exchange. Its question goes to the top, with its answer coming under it.
    pub(super) starts_at: Option<String>,
    /// What stays over the frame of the text.
    pub(super) over: Vec<Row>,
    /// The rows of the text, inside its frame.
    pub(super) text: Vec<Row>,
    /// What stays under it.
    pub(super) under: Vec<Row>,
    /// Where the text cursor is in the text, by row and cell.
    pub(super) cursor: (usize, usize),
}

/// The side chat of `screen` in rows of `pen`, with its text in rows of `text`.
pub(super) fn chat(screen: &RunScreen, pen: Pen<'_>, text: Pen<'_>) -> Chat {
    let theme = pen.theme;
    let mut chat = Chat::default();
    let intro = Piece::new(PieceId::Loose("intro"), rows(pen.muted(SIDE_CHAT_INTRO)));
    chat.roll.push(Arc::new(intro));
    for (at, row) in screen.window.side_chat().into_iter().enumerate() {
        let space = Piece::new(
            PieceId::part("space", format!("{at:06}")),
            vec![Row::default()],
        );
        chat.roll.push(Arc::new(space));
        let name = format!("exchange:{at:06}");
        let painted = match row {
            ChatRow::Moment(words) => {
                let line = theme.route_link();
                rows(pen.muted(&format!("{line} {words} {line}")))
            }
            ChatRow::Exchange(exchange) => {
                chat.starts_at = Some(name.clone());
                painted(pen, &exchange)
            }
        };
        let piece = Piece::new(PieceId::Entry(name), painted);
        chat.roll.push(Arc::new(piece));
    }

    let asks = screen.window.chat_box();
    // They give way to what a person writes.
    if asks.text.is_empty() {
        for (at, question) in asks.suggestions.iter().enumerate() {
            let sign = ratatui::text::Span::styled(format!("{} ", theme.sep()), theme.muted());
            let lines = pen.narrower(INSIDE).prose(question, theme.body());
            let stop = Stop::Suggestion(at);
            chat.over.extend(pressing_first(stop, after(sign, lines)));
        }
    }
    if let Some(about) = &asks.about {
        let row = (pen.row())
            .say(theme.passage_bar(), theme.tone(Tone::Accent))
            .gap(1)
            .say(pen.clean(about), theme.tone(Tone::Accent))
            .gap(1)
            .stop(Stop::DropAbout, theme.words("×"), theme.muted());
        chat.over.push(pen.end(row));
    }
    let buffer = &screen.texts.question;
    let written = written_text(buffer, asks.placeholder, text.cells, ASK_ROWS, theme);
    chat.cursor = written.cursor;
    let mut stop = Some(Stop::ChatText);
    for line in written.lines {
        let row = Row::plain(line);
        chat.text.push(match stop.take() {
            Some(stop) => whole_row(stop, row),
            None => row,
        });
    }
    if let Some(off) = &asks.off {
        chat.under = rows(pen.prose(off, theme.tone(Tone::Warning)));
    } else if let Some(cost) = &asks.cost {
        chat.under = vec![used_today(pen, cost)];
    }
    chat
}

/// Who answers, and what the person used of the day's limit, or this chat where a day has none.
fn used_today(pen: Pen<'_>, cost: &ChatCost) -> Row {
    let theme = pen.theme;
    let mut row = pen.row().say(pen.clean(&cost.answered_by), theme.muted());
    if let Some(amount) = &cost.amount {
        let used = usage::signed(cost.level, &pen.clean(amount), theme.body(), theme);
        let apart = format!(" {} ", theme.sep());
        row = row.say(apart, theme.muted()).all(used);
    }
    let room = pen.cells.saturating_sub(row.used + usage::GAP);
    let bar = cost.bar.as_ref().map(surco_bar);
    let bar = bar.map(|bar| usage::drawn(&bar, cost.level, room.min(DAY_BAR), theme));
    match bar.filter(|bar| !bar.is_empty()) {
        Some(bar) => pen.end(row.gap(usage::GAP).all(bar)),
        None => pen.end(row),
    }
}

/// The rows of one thing to press: its first row is where the cursor stands.
fn pressing_first(stop: Stop, rows: Vec<Row>) -> Vec<Row> {
    let mut stop = Some(stop);
    let rows = rows.into_iter().map(|row| match stop.take() {
        Some(stop) => super::pen::pressing(stop, row),
        None => row,
    });
    rows.collect()
}

fn painted(pen: Pen<'_>, exchange: &ExchangeView) -> Vec<Row> {
    let theme = pen.theme;
    let accent = theme.tone(Tone::Accent);
    let mut painted = Vec::new();
    if let Some(about) = &exchange.about {
        let sign = format!("{} ", theme.passage_bar());
        let sign = ratatui::text::Span::styled(sign, accent);
        painted.extend(after(sign, pen.narrower(INSIDE).muted(about)));
    }
    let sign = ratatui::text::Span::styled(format!("{} ", theme.said_glyph()), accent);
    painted.extend(after(
        sign,
        pen.narrower(INSIDE).prose(&exchange.question, accent),
    ));
    painted.extend(rows(pen.body(exchange.answer.trim())));
    if let Some(by) = &exchange.by {
        let sign = format!("{} ", theme.relay_glyph());
        let sign = ratatui::text::Span::styled(sign, theme.primary());
        painted.extend(after(sign, pen.narrower(INSIDE).muted(by)));
    }
    if let Some(reading) = &exchange.reading {
        painted.extend(rows(pen.muted(reading)));
    }
    let Some(id) = exchange.id else {
        return painted;
    };
    let mut line = pen.row();
    for (at, cite) in exchange.cites.iter().enumerate() {
        let words = pen.narrower(INSIDE).short(&cite.label);
        let words = format!("[{words}]");
        let cells = crate::geometry::display_width(&words);
        if line.used > 0 && line.used + 1 + cells > pen.cells {
            painted.push(pen.end(std::mem::take(&mut line)));
        }
        let gap = usize::from(line.used > 0);
        line = (line.gap(gap)).stop(
            Stop::Cite {
                exchange: id,
                cite: at,
            },
            words,
            accent,
        );
    }
    if line.used > 0 {
        painted.push(pen.end(line));
    }
    if let Some(problem) = &exchange.problem {
        painted.extend(rows(pen.prose(problem, theme.tone(Tone::Warning))));
    }
    let mut acts = pen.row();
    if let Some(draft) = &exchange.draft {
        let [starts, ends] = theme.button_frame();
        let words = format!("{starts}{}{ends}", pen.clean(draft));
        acts = acts
            .stop(Stop::UseDraft(id), words, theme.button(false))
            .gap(INSIDE);
    }
    if exchange.stops {
        acts = acts.stop(Stop::EndAnswer, "Stop", accent).gap(INSIDE);
    }
    if exchange.asks_again {
        acts = acts
            .stop(Stop::AskAgain(id), "Ask again", accent)
            .gap(INSIDE);
    }
    if exchange.copies {
        acts = acts.stop(Stop::CopyAnswer(id), "Copy", theme.muted());
    }
    if acts.used > 0 {
        painted.push(pen.end(acts));
    }
    if let Some(used) = exchange.used {
        painted.extend(indented(0, pen.muted(used)));
    }
    painted
}
