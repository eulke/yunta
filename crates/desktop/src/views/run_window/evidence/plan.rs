//! What a plan says besides its tasks: how it works, what it leaves out, what can go wrong.

use yunta_domain::document::{Part, Passage, PlanChoice, TasksDocument};
use yunta_domain::id::Digest;
use yunta_render::run_window::evidence::{prepared_by, prepared_says, proofs_say};
use yunta_render::run_window::Quoted;

use super::{planned_code, read, Desk};
use crate::run_window::Pointed;
use crate::views::run_window::piece::{Does, Piece, Telling, Voice, SECTION};
use crate::views::run_window::thread::why;

pub(super) fn rest(tell: &mut Telling, desk: &mut Desk, document: &Digest) {
    let Some(held) = read(tell, tell.screen.shelf.plans.get(document), "the plan") else {
        return;
    };
    let plan = &held.plan;
    how_it_works(tell, document, plan);
    for (at, shape) in plan.shapes.iter().enumerate() {
        if at == 0 {
            tell.heading("shapes", SECTION, "Shapes");
        }
        let name = format!("shape:{}", shape.name);
        let says = format!("`{}` in `{}`", shape.name, shape.file);
        tell.say(&name, 6., Voice::Body, says);
        if let Some(code) = &shape.code {
            let part = Part::Shape {
                name: shape.name.clone(),
            };
            let name = format!("{name}/code");
            planned_code(tell, desk, &name, document, code, part, &shape.file);
        }
    }
    let choices: Vec<PlanChoice> = plan.choices.clone();
    for (at, choice) in choices.iter().enumerate() {
        if at == 0 {
            tell.heading("choices", SECTION, "Choices made for you");
        }
        let name = format!("choice:{}", choice.id);
        tell.say(&name, 8., Voice::Soft, choice.question.clone());
        let chose = format!("{name}/chose");
        tell.say(&chose, 2., Voice::Strong, choice.choice.clone());
        why(tell, &name, document, choice);
    }
    let left = ("out_of_scope", "Out of scope", Part::OutOfScope);
    listed(tell, document, left, &plan.out_of_scope);
    let risks = ("risks", "Risks", Part::Risks);
    listed(tell, document, risks, &plan.risks);
    tell.heading("proofs", SECTION, "Its proofs");
    tell.say("proofs/say", 4., Voice::Body, proofs_say(&held));
    let thread = tell.screen.window.thread();
    if let Some(by) = thread.and_then(|thread| prepared_by(thread, document)) {
        tell.say("prepared", SECTION, Voice::Soft, prepared_says(by));
    }
}

fn how_it_works(tell: &mut Telling, document: &Digest, plan: &TasksDocument) {
    let texts = [&plan.description, &plan.design];
    let texts: Vec<&String> = texts.into_iter().flatten().collect();
    if texts.is_empty() {
        return;
    }
    tell.heading("how", 0., "How it works");
    for (at, text) in texts.iter().enumerate() {
        tell.say(&format!("how/{at}"), 6., Voice::Body, (*text).clone());
    }
    tell.notes_on("how", 6., &Part::Plan, None);
    let whole = Quoted {
        part: Part::Plan,
        passage: None,
        document: Some(document.clone()),
        removed: false,
        words: texts.last().map(|text| (*text).clone()).unwrap_or_default(),
    };
    tell.acts("how/acts", 8., whole);
}

/// What a plan lists, one line each. The one a person points at offers what to do with it.
fn listed(
    tell: &mut Telling,
    document: &Digest,
    (name, title, part): (&str, &str, Part),
    items: &[String],
) {
    let pointed = tell.screen.pointed().filter(|at| at.part == part).cloned();
    for (at, item) in items.iter().enumerate() {
        if at == 0 {
            tell.heading(name, SECTION, title.to_string());
        }
        let line = u32::try_from(at + 1).unwrap_or(u32::MAX);
        let passage = Some(Passage {
            start: line,
            end: line,
        });
        let here = Pointed {
            part: part.clone(),
            passage,
            removed: false,
        };
        let is_chosen = pointed.as_ref() == Some(&here);
        let row = format!("{name}/{line}");
        let piece = Piece::Pointable {
            words: item.clone().into(),
            chosen: is_chosen,
            does: Does::Point((!is_chosen).then_some(here)),
        };
        tell.press(&row, 2., piece);
        tell.notes_on(&row, 4., &part, passage);
        if is_chosen {
            let place = Quoted {
                part: part.clone(),
                passage,
                document: Some(document.clone()),
                removed: false,
                words: item.clone(),
            };
            tell.acts(&format!("{row}/acts"), 4., place);
        }
    }
}
