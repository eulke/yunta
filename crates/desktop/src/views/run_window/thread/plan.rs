//! A plan with the state of its tasks. One that another round replaced is a line.

use gpui::SharedString;
use yunta_domain::document::{Part, PlanChoice, TasksDocument};
use yunta_domain::id::Digest;
use yunta_protocol::thread::{PlanStanding, ThreadEntryBody};
use yunta_render::run_window::{plan_says, Quoted};

use super::{fact, put_title, show, title, ENTRY};
use crate::run_window::Evidence;
use crate::views::run_window::piece::{Mark, Piece, Telling, Title, Voice};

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
        fact(tell, Mark::Quiet, "", &says);
        return;
    }
    let came_before = decision.as_ref().filter(|_| *round > 1);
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
                ..title(says, headline.clone())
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
        if let Some(says) = whole.and_then(|whole| the_rest(&whole.plan)) {
            let document = document.clone();
            tell.press("rest", 0., Piece::Rest { document, says });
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
    if !choice.alternatives.is_empty() {
        let others = choice.alternatives.join(" · ");
        let says = format!("Alternatives considered: {others}");
        tell.say(&format!("{name}/others"), 4., Voice::Soft, says);
    }
    if !choice.answers.is_empty() {
        let says = format!("Answers {}", choice.answers.join(", "));
        tell.say(&format!("{name}/answers"), 4., Voice::Soft, says);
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

/// What the card leaves out: `How it works · 2 risks · 1 left out`.
fn the_rest(plan: &TasksDocument) -> Option<SharedString> {
    let explains = plan.design.is_some() || plan.description.is_some();
    let risks = match plan.risks.len() {
        0 => None,
        1 => Some("1 risk".to_string()),
        many => Some(format!("{many} risks")),
    };
    let left = plan.out_of_scope.len();
    let says: Vec<String> = [
        explains.then(|| "How it works".to_string()),
        risks,
        (left > 0).then(|| format!("{left} left out")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!says.is_empty()).then(|| says.join(" · ").into())
}
