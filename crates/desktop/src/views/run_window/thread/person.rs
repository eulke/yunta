//! What people said: the request, their words to an agent and the ones that went with an answer.

use gpui::SharedString;
use yunta_domain::event::RunFollows;
use yunta_protocol::thread::DecisionState;
use yunta_render::run_window::{
    decision_says, follows_say, message_says, Action, LineTone, MessageState, OutgoingMessage,
    SEND_AGAIN, TAKE_BACK,
};

use super::ENTRY;
use crate::views::run_window::piece::{Aside, Does, Piece, Telling};
use crate::views::run_window::text::{Spot, Words};

/// A request longer than this opens on demand: it is a document, and the thread is about the run.
const LONG_REQUEST: usize = 1_200;

/// As above, for one with many short lines.
const LONG_REQUEST_LINES: usize = 16;

/// Between a bubble and the line under it: close enough to read as one thing.
const UNDER: f32 = 4.;

/// Between the bubbles of one act.
const TOGETHER: f32 = 6.;

fn bubble(tell: &mut Telling, name: &str, above: f32, place: Option<&str>, text: &str) {
    let piece = Piece::Bubble {
        spot: Spot::whole(tell.key(name)),
        place: place.map(|place| place.to_string().into()),
        words: Words::plain(text.trim().to_string()),
        cut: false,
        quiet: false,
    };
    tell.put(name, above, piece);
}

fn under(tell: &mut Telling, tone: LineTone, says: Vec<Aside>) {
    let mut row = tell.row(
        "under",
        UNDER,
        Piece::Under {
            tone,
            says: says.clone(),
        },
    );
    for (at, aside) in says.iter().enumerate() {
        if matches!(aside, Aside::Press { .. }) {
            row = row.control(tell.key(&format!("under/{at}")));
        }
    }
    tell.add(row);
}

fn words(text: impl Into<SharedString>) -> Aside {
    Aside::Words(text.into())
}

fn press(label: impl Into<SharedString>, does: Does) -> Aside {
    Aside::Press {
        label: label.into(),
        does,
    }
}

/// What the person asked for.
pub(super) fn request(tell: &mut Telling, text: &str, follows: Option<&RunFollows>) {
    let text = text.trim();
    let long = text.chars().count() > LONG_REQUEST || text.lines().count() > LONG_REQUEST_LINES;
    let row = tell.key("");
    let open = tell.is_open(&row, false);
    tell.put(
        "",
        ENTRY,
        Piece::Bubble {
            spot: Spot::whole(row.clone()),
            place: None,
            words: Words::plain(text.to_string()),
            cut: long && !open,
            quiet: false,
        },
    );
    let mut says = Vec::new();
    if long {
        let label = if open {
            "Show less"
        } else {
            "Show the whole request"
        };
        says.push(press(label, Does::Turn { row, open: !open }));
    }
    if let Some(follows) = follows {
        for (at, line) in follows_say(follows).into_iter().enumerate() {
            says.push(if at == 0 {
                press(line, Does::OpenRun(follows.run.clone()))
            } else {
                words(line)
            });
        }
    }
    if !says.is_empty() {
        under(tell, LineTone::Plain, says);
    }
}

/// What the person told an agent.
pub(super) fn message(tell: &mut Telling, to: &str, by: &str, text: &str, interrupts: bool) {
    let above = if text.is_empty() {
        ENTRY
    } else {
        bubble(tell, "", ENTRY, None, text);
        UNDER
    };
    let says = message_says(to, interrupts);
    let says = if by == "you" {
        says
    } else {
        format!("{by} · {says}")
    };
    let mut row = tell.row(
        "under",
        above,
        Piece::Under {
            tone: LineTone::Plain,
            says: vec![words(says)],
        },
    );
    row.begins = text.is_empty();
    tell.add(row);
}

/// What the person told an agent and the thread does not have yet.
pub(super) fn outgoing(tell: &mut Telling, message: &OutgoingMessage) {
    bubble(tell, "", ENTRY, None, &message.text);
    let mut says = vec![words(message.says.clone())];
    if message.sends_again {
        let does = Does::Act(Action::SendAgain(message.ticket));
        says.push(press(SEND_AGAIN, does));
    }
    let lost = matches!(message.state, MessageState::NotSent { .. });
    if lost {
        let does = Does::Act(Action::TakeBack(message.ticket));
        says.push(press(TAKE_BACK, does));
    }
    let tone = if lost { LineTone::Bad } else { LineTone::Plain };
    under(tell, tone, says);
}

/// An answer with words of its own: they are the person's, so they read as such.
pub(super) fn answer(tell: &mut Telling, state: &DecisionState) {
    let DecisionState::Answered { text, notes, .. } = state else {
        return;
    };
    let mut above = ENTRY;
    for (at, note) in notes.iter().enumerate() {
        let name = format!("note:{at}");
        bubble(tell, &name, above, Some(&note.place), &note.text);
        above = TOGETHER;
    }
    if let Some(text) = text {
        bubble(tell, "words", above, None, text);
    }
    if let Some(says) = decision_says(state) {
        under(tell, LineTone::Plain, vec![words(says)]);
    }
}
