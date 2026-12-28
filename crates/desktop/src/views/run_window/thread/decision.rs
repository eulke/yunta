//! A decision of the run. What an open one asks stands in the box. The thread shows it where the
//! box holds another one or the reader cannot answer, and shows its questions, answered here.

use yunta_domain::id::DecisionId;
use yunta_domain::mark::Marked;
use yunta_protocol::thread::{DecisionState, ThreadEntryBody};
use yunta_render::run_window::evidence::recovery_says;
use yunta_render::run_window::{decision_says, QuestionControl, QuestionsCard};

use super::{fact, person, put_title, title, ENTRY};
use crate::views::run_window::piece::{Piece, Stands, Telling, Title, Voice};
use crate::views::signs::Things;

/// What is counted of the card.
const QUESTIONS: Things = Things {
    one: "question",
    many: "questions",
    done: "answered",
};

pub(super) fn decision(tell: &mut Telling, body: &ThreadEntryBody) {
    let ThreadEntryBody::Decision {
        decision, state, ..
    } = body
    else {
        return;
    };
    match state {
        DecisionState::Answered { text, notes, .. } if text.is_some() || !notes.is_empty() => {
            person::answer(tell, state);
        }
        DecisionState::Answered { answer, .. } => {
            let says = decision_says(state).unwrap_or_default();
            fact(tell, Some(state.mark()), answer, &says);
        }
        DecisionState::Closed => {
            let says = decision_says(state).unwrap_or_default();
            fact(tell, Some(state.mark()), "", &says);
        }
        DecisionState::Open { .. } => {
            let mut waiting = tell.screen.window.waiting().into_iter();
            if let Some(waits) = waiting.find(|waits| waits.decision == *decision) {
                let answerable = waits.answerable;
                let waits = Piece::Waits {
                    waits: Box::new(waits),
                    mark: state.mark(),
                };
                tell.card(ENTRY, |tell| {
                    if answerable {
                        tell.press("waits", 0., waits);
                    } else {
                        tell.put("waits", 0., waits);
                    }
                });
            }
            if let Some(card) = tell.screen.window.questions(decision) {
                questions(tell, decision, card);
            }
            how_to_recover(tell, recovery_says(body));
        }
    }
}

/// How to go on while a failure waits, and where to try it without spending anything.
fn how_to_recover(tell: &mut Telling, ways: &[&'static str]) {
    if ways.is_empty() {
        return;
    }
    let name = "recover";
    let open = tell.is_open(&tell.key(name), false);
    let label = "How to recover".into();
    tell.press(name, ENTRY, Piece::Fold { label, open });
    if !open {
        return;
    }
    for (at, way) in ways.iter().enumerate() {
        tell.say(&format!("{name}/{at}"), 4., Voice::Soft, *way);
    }
}

fn questions(tell: &mut Telling, decision: &DecisionId, card: QuestionsCard) {
    tell.card(ENTRY, |tell| {
        let stands = Stands::Filled {
            of: card.answered,
            things: QUESTIONS,
        };
        put_title(
            tell,
            Title {
                stands: Some(stands),
                ..title("Questions", "")
            },
        );
        for question in card.rows {
            let name = format!("question:{}", question.id);
            let controls = match &question.control {
                QuestionControl::Text => 1,
                QuestionControl::Choice(values) => values.len(),
                QuestionControl::YesOrNo => 2,
            };
            let mut row = tell.row(
                &name,
                0.,
                Piece::Question {
                    decision: decision.clone(),
                    row: Box::new(question),
                },
            );
            for at in 0..controls {
                let id = format!("{}/{at}", row.key);
                row = row.control(id);
            }
            tell.add(row);
        }
    });
}
