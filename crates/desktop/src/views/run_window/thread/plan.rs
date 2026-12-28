//! A plan with the state of its tasks. One that another round replaced is a line.

use gpui::SharedString;
use yunta_domain::breakdown::Breakdown;
use yunta_domain::document::{Part, PlanChoice};
use yunta_domain::id::Digest;
use yunta_domain::mark::Marked;
use yunta_protocol::thread::{PlanStanding, ThreadEntryBody};
use yunta_render::mark::who_answers_a_task;
use yunta_render::run_window::evidence::{choice_adds, rest_says};
use yunta_render::run_window::{plan_says, Quoted};

use super::{fact, put_title, show, title, ENTRY};
use crate::run_window::Evidence;
use crate::views::run_window::piece::{Piece, Stands, Telling, Title, Voice};
use crate::views::signs::TASKS;

pub(super) fn plan(tell: &mut Telling, body: &ThreadEntryBody) {
    let ThreadEntryBody::Plan {
        document,
        round,
        standing,
        decision,
        headline,
        summary,
        tasks,
        choices,
        ..
    } = body
    else {
        return;
    };
    let says = plan_says(*standing, *round);
    if *standing == PlanStanding::Replaced {
        fact(tell, Some(standing.mark()), "", &says);
        return;
    }
    let came_before = decision.as_ref().filter(|_| *round > 1);
    let is_counted = *standing != PlanStanding::Proposed;
    let beside = match came_before {
        // The count takes the place of the words that say what changed.
        Some(_) if is_counted => format!("round {round}"),
        None if is_counted => String::new(),
        _ => headline.clone(),
    };
    let stands = is_counted.then(|| {
        let run = tell.screen.window.run();
        let states = tasks.iter().map(|task| task.state);
        Stands::Filled {
            of: Breakdown::read_by(|state| who_answers_a_task(run, *state), states),
            things: TASKS,
        }
    });
    let whole = (tell.screen.shelf.plans.get(document)).and_then(|paper| paper.here.clone());
    tell.card(ENTRY, |tell| {
        let opens = came_before.map(|decision| {
            show(Evidence::RoundBefore {
                decision: decision.clone(),
            })
        });
        put_title(
            tell,
            Title {
                opens,
                stands,
                ..title(says, beside)
            },
        );
        if !summary.is_empty() {
            tell.say("summary", 0., Voice::Body, summary.clone());
        }
        for (at, task) in tasks.iter().enumerate() {
            let piece = Piece::Task {
                document: document.clone(),
                task: Box::new(task.clone()),
                number: at + 1,
            };
            tell.press(&format!("task:{}", task.id), 0., piece);
        }
        if !choices.is_empty() {
            let heading = Piece::Rule {
                heading: "Choices made for you".into(),
                beside: SharedString::default(),
            };
            tell.put("choices", 0., heading);
        }
        for choice in choices {
            let name = format!("choice:{}", choice.id);
            let open = tell.is_open(&tell.key(&name), false);
            let piece = Piece::Choice {
                choice: Box::new(choice.clone()),
                open,
            };
            tell.press(&name, 0., piece);
            if open {
                why(tell, &name, document, choice);
            }
        }
        if let Some(says) = whole.and_then(|whole| rest_says(&whole.plan)) {
            let document = document.clone();
            tell.press(
                "rest",
                0.,
                Piece::Rest {
                    document,
                    says: says.into(),
                },
            );
        }
    });
}

/// Why an agent chose what it chose for the person, and what it passed over.
pub(in crate::views::run_window) fn why(
    tell: &mut Telling,
    name: &str,
    document: &Digest,
    choice: &PlanChoice,
) {
    let part = Part::Choice {
        id: choice.id.clone(),
    };
    tell.say(&format!("{name}/why"), 4., Voice::Body, choice.why.clone());
    for (at, says) in choice_adds(choice).into_iter().enumerate() {
        tell.say(&format!("{name}/adds:{at}"), 4., Voice::Soft, says);
    }
    tell.notes_on(name, 6., &part, None);
    let place = Quoted {
        part,
        passage: None,
        document: Some(document.clone()),
        removed: false,
        words: choice.choice.clone(),
    };
    tell.acts(&format!("{name}/acts"), 8., place);
}
