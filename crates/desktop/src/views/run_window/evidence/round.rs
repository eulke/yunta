//! What was answered the last time a plan came to be read, and what came of it.

use gpui::SharedString;
use yunta_domain::id::DecisionId;
use yunta_render::run_window::evidence::{round_before, NoteBefore, NOTHING_BEFORE_THIS_ROUND};
use yunta_render::run_window::LineTone;

use super::{entries, read};
use crate::views::run_window::piece::{Piece, Telling, Voice, SECTION};

pub(super) fn before(tell: &mut Telling, decision: &DecisionId) {
    let paper = tell.screen.shelf.decisions.get(decision);
    let Some(view) = read(tell, paper, "the round before") else {
        return;
    };
    let Some(before) = round_before(&view, entries(tell.screen)) else {
        tell.say("nothing", 0., Voice::Soft, NOTHING_BEFORE_THIS_ROUND);
        return;
    };
    if let Some(took) = before.took {
        tell.say("took", 0., Voice::Strong, took);
    }
    if let Some(text) = before.text {
        tell.say("text", 6., Voice::Body, text);
    }
    for (at, note) in before.notes.into_iter().enumerate() {
        if at == 0 {
            tell.heading("notes", SECTION, "What became of each note");
        }
        what_became_of(tell, at, note);
    }
    let moved = before.moved.into_iter().map(SharedString::from);
    tell.items("moved", "What changed since", moved, false);
}

fn what_became_of(tell: &mut Telling, at: usize, note: NoteBefore) {
    let name = format!("note:{at}");
    tell.say(&format!("{name}/place"), 8., Voice::Soft, note.place);
    let piece = Piece::Noted {
        words: note.words.into(),
        says: note.by.into(),
        tone: LineTone::Plain,
    };
    tell.put(&name, 2., piece);
    for (nth, line) in note.says.into_iter().enumerate() {
        tell.say(
            &format!("{name}/says:{nth}"),
            4.,
            line.tone.into(),
            line.text,
        );
    }
}
