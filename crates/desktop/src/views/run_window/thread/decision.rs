//! A decision of the run. What an open one asks stands in the box, so the thread shows only its
//! questions, which are answered here, or the way to one that has none while another is in the box.

use yunta_domain::event::DecisionKind;
use yunta_domain::id::DecisionId;
use yunta_protocol::thread::{DecisionState, ThreadEntryBody};
use yunta_render::run_window::{decision_says, QuestionControl, QuestionsCard};

use super::{fact, person, put_title, title, ENTRY};
use crate::views::run_window::piece::{Mark, Piece, Telling, Voice};

pub(super) fn decision(tell: &mut Telling, body: &ThreadEntryBody) {
    let ThreadEntryBody::Decision {
        decision,
        decision_kind,
        question,
        detail,
        caution,
        state,
        ..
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
            fact(tell, Mark::Done, answer, &says);
        }
        DecisionState::Closed => {
            let says = decision_says(state).unwrap_or_default();
            fact(tell, Mark::Quiet, "", &says);
        }
        DecisionState::Open { .. } => {
            let mut waiting = tell.screen.window.waiting().into_iter();
            if let Some(card) = tell.screen.window.questions(decision) {
                questions(tell, decision, card);
            } else if waiting.any(|one| one.decision == *decision) {
                tell.card(ENTRY, |tell| {
                    let piece = Piece::Asks {
                        decision: decision.clone(),
                        question: question.clone().into(),
                        detail: detail.clone().into(),
                        caution: caution.clone().map(Into::into),
                    };
                    tell.press("answer", 0., piece);
                });
            }
            if *decision_kind == DecisionKind::Failure {
                how_to_recover(tell);
            }
        }
    }
}

/// How to go on while a failure waits, and where to try it without spending anything.
fn how_to_recover(tell: &mut Telling) {
    let name = "recover";
    let open = tell.is_open(&tell.key(name), false);
    let label = "How to recover".into();
    tell.press(name, ENTRY, Piece::Fold { label, open });
    if !open {
        return;
    }
    let ways = [
        "To change the code, answer with what should change, or stop the run and start over.",
        "`yunta practice --failure` practices it in a project of its own, with no provider.",
    ];
    for (at, way) in ways.into_iter().enumerate() {
        tell.say(&format!("{name}/{at}"), 4., Voice::Soft, way);
    }
}

/// What the run asks before it goes on, answered here and sent from the box.
fn questions(tell: &mut Telling, decision: &DecisionId, card: QuestionsCard) {
    tell.card(ENTRY, |tell| {
        put_title(tell, title("Questions", card.answered));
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
