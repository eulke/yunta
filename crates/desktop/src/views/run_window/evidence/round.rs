//! What was answered the last time a plan came to be read, and what came of it.

use yunta_domain::id::DecisionId;
use yunta_protocol::views::{NoteState, NoteView, PartDiffState};
use yunta_render::run_window::{option_words, LineTone, Quoted};

use super::read;
use crate::views::run_window::piece::{short_commit, Piece, Telling, Voice, SECTION};

const fn came_of_it(state: PartDiffState) -> &'static str {
    match state {
        PartDiffState::New => "new",
        PartDiffState::Changed => "changed",
        PartDiffState::Gone => "gone",
        PartDiffState::Stands => "stands as it was",
        PartDiffState::Settled => "settled",
    }
}

pub(super) fn before(tell: &mut Telling, decision: &DecisionId) {
    let paper = tell.screen.shelf.decisions.get(decision);
    let Some(view) = read(tell, paper, "the round before") else {
        return;
    };
    let Some(before) = &view.previous_round else {
        let says = "Nothing came before this round.";
        tell.say("nothing", 0., Voice::Soft, says);
        return;
    };
    let taken = &before.option_taken;
    let labelled = view.menu.iter().find(|entry| entry.option == *taken);
    let took = option_words(taken, labelled.and_then(|entry| entry.label.as_deref()));
    tell.say("took", 0., Voice::Strong, took);
    if let Some(text) = &before.answer_text {
        tell.say("text", 6., Voice::Body, text.clone());
    }
    for (at, note) in before.notes.iter().enumerate() {
        if at == 0 {
            tell.heading("notes", SECTION, "What became of each note");
        }
        what_became_of(tell, at, note);
    }
    let changed = before.part_changes.iter();
    let (stands, moved): (Vec<_>, Vec<_>) =
        changed.partition(|(_, state)| **state == PartDiffState::Stands);
    let moved = moved.into_iter().map(|(part, state)| {
        let part = part.replacen(':', " ", 1).replace('_', " ");
        format!("{part} · {}", came_of_it(*state)).into()
    });
    let stands = match stands.len() {
        0 => None,
        1 => Some("1 more stands as it was".into()),
        several => Some(format!("{several} more stand as they were").into()),
    };
    tell.items("moved", "What changed since", moved.chain(stands), false);
}

fn what_became_of(tell: &mut Telling, at: usize, note: &NoteView) {
    let place = Quoted {
        part: note.part.clone(),
        passage: note.passage,
        document: None,
        removed: false,
        words: String::new(),
    };
    let status = (note.passage_status)
        .map(|status| format!(" · {}", came_of_it(status)))
        .unwrap_or_default();
    let name = format!("note:{at}");
    let says = format!("{}{status}", place.place());
    tell.say(&format!("{name}/place"), 8., Voice::Soft, says);
    let piece = Piece::Noted {
        words: note.text.clone().into(),
        says: note.author.clone().into(),
        tone: LineTone::Plain,
    };
    tell.put(&name, 2., piece);
    if note.state == NoteState::ReachedNoSession {
        let says = "No agent read it.";
        tell.say(&format!("{name}/unread"), 4., Voice::Caution, says);
    }
    for (nth, answer) in note.answers.iter().enumerate() {
        let followed = if answer.followed {
            "Followed"
        } else {
            "Not followed"
        };
        let commit: Option<String> =
            (answer.commit.as_ref()).map(|commit| format!(" in {}", short_commit(commit)));
        let lost = if answer.work_not_kept {
            " Its work was not kept."
        } else {
            ""
        };
        let says = format!(
            "{followed}{}: {}{lost}",
            commit.unwrap_or_default(),
            answer.text
        );
        let voice = if answer.followed {
            Voice::Body
        } else {
            Voice::Caution
        };
        tell.say(&format!("{name}/answer:{nth}"), 4., voice, says);
    }
}
