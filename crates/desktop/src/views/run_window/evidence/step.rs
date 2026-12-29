//! One step of a plan: what it does, what it changes and leaves, what can go wrong in it, how it
//! is proved, and what its agent said.
//!
//! What it does and how it stands are worded by the daemon. Its code, its proof and its limits are
//! of the plan itself, by the same id.

use yunta_domain::document::{Part, Passage};
use yunta_domain::plan::card::{PlanEvidence, StepPane, UnplannedView};
use yunta_domain::plan::{PlanPlace, PlanShape, PlanStep};
use yunta_protocol::thread::RunPlan;
use yunta_protocol::views::FindingView;
use yunta_render::run_window::evidence::{
    finding_is_about, findings_of, heading, proof_files_of, proves_of,
};

use super::{planned_code, planned_file, Desk};
use crate::run_window::plan::work_on;
use crate::views::run_window::piece::{Does, Piece, Telling, Voice, SECTION};
use crate::views::run_window::plan::{OnPlan, PlanRow, PlanSays, Presses};

/// What a check says of itself starts under its words, past the mark of the check.
const UNDER_ITS_WORDS: f32 = 16.;

/// Over the name of a file, which starts what is said of it.
const NEXT_FILE: f32 = 6.;

pub(super) fn step(
    tell: &mut Telling,
    desk: &mut Desk,
    on: &OnPlan,
    read: &RunPlan,
    pane: &StepPane,
) {
    what_it_does(tell, on, pane);
    what_it_changes(tell, desk, on, pane);
    for (at, one) in pane.also.iter().enumerate() {
        not_in_the_plan(tell, on, at, one);
    }
    said(tell, "leaves", heading::LEAVES, pane.leaves.as_slice());
    said(tell, "risks", heading::RISKS, &pane.risks);
    said(tell, "choices", heading::CHOICES, &pane.choices);
    let planned = read.plan.steps.iter().find(|step| step.id == pane.step.id);
    if let Some(planned) = planned {
        from_the_plan(tell, desk, on, read, planned);
    }
    let work = work_on(tell.screen.entries(), &on.entry, &pane.step.id);
    if !work.sessions.is_empty() {
        tell.heading("talk", SECTION, heading::TALK);
        desk.talks.tell(tell, &work.sessions, work.goes_on, 8.);
    }
}

fn what_it_does(tell: &mut Telling, on: &OnPlan, pane: &StepPane) {
    tell.say("does", 0., Voice::Body, pane.does.clone());
    let tags = PlanSays::Tags {
        says: pane.says.clone(),
        undo: pane.undo.clone(),
    };
    let tags = tell.plan_row("tags", PlanRow::beside(on, tags));
    tell.add(tags.above(8.));
    if let Some(why) = &pane.left_out {
        tell.say("left_out", 8., Voice::Body, why.clone());
    }
    let part = Part::Step {
        step: pane.step.id.clone(),
    };
    tell.notes_on("notes", 8., &part, None);
    let place = PlanPlace {
        part,
        passage: None,
    };
    tell.acts("acts", 12., on.quoted(&place, &pane.title));
    if let Some(wording) = &pane.wording {
        tell.heading("wording", SECTION, wording.title.clone());
        let words = PlanSays::Wording(wording.text.clone());
        let words = tell.plan_row("wording/text", PlanRow::beside(on, words));
        tell.add(words.above(6.));
    }
}

fn what_it_changes(tell: &mut Telling, desk: &mut Desk, on: &OnPlan, pane: &StepPane) {
    for (at, file) in pane.changes.iter().enumerate() {
        if at == 0 {
            tell.heading("changes", SECTION, heading::CHANGES);
        }
        let name = format!("change:{at}");
        tell.code(&name, NEXT_FILE, Voice::Strong, file.path.clone());
        let part = Part::Change {
            step: pane.step.id.clone(),
            path: file.path.clone(),
        };
        let name = format!("{name}/code");
        planned_file(tell, desk, &name, &on.document, file, &part);
    }
}

/// A file the step changed that its plan does not name, or one it went on without.
fn not_in_the_plan(tell: &mut Telling, on: &OnPlan, at: usize, one: &UnplannedView) {
    let name = format!("also:{at}");
    tell.heading(&name, SECTION, one.heading.clone());
    let mut path = PlanRow::beside(on, PlanSays::Path(one.path.clone()));
    if one.changed {
        let of = PlanEvidence::Change {
            path: one.path.clone(),
        };
        let label = format!("Change of {}", one.path);
        let presses = Presses::of(&tell.screen.window, on);
        path.presses = presses
            .evidence("change", &label, &of)
            .showing("Change")
            .all();
    }
    let path = tell.plan_row(&format!("{name}/path"), path);
    tell.add(path.above(4.));
    let says = [("why", &one.why), ("review", &one.review)];
    for (what, says) in says {
        if let Some(says) = says {
            tell.say(&format!("{name}/{what}"), 4., Voice::Body, says.clone());
        }
    }
}

fn said(tell: &mut Telling, name: &str, title: &str, says: &[String]) {
    for (at, one) in says.iter().enumerate() {
        if at == 0 {
            tell.heading(name, SECTION, title.to_string());
        }
        tell.say(&format!("{name}/{at}"), 4., Voice::Body, one.clone());
    }
}

/// What only the plan itself says of a step: its proof, its limits and what it is built on.
fn from_the_plan(
    tell: &mut Telling,
    desk: &mut Desk,
    on: &OnPlan,
    read: &RunPlan,
    planned: &PlanStep,
) {
    folded_proof(tell, desk, on, read, planned);
    if let Some(why) = &planned.unproven {
        let above = if planned.criteria.is_empty() {
            tell.heading("unproven/heading", SECTION, heading::PROOF);
            4.
        } else {
            SECTION
        };
        tell.say("unproven", above, Voice::Body, why.clone());
    }
    let found = tell.screen.window.thread().map(findings_of);
    let about: Vec<FindingView> = (found.into_iter().flatten())
        .filter(|finding| !finding.settled && finding_is_about(finding, planned))
        .cloned()
        .collect();
    for (at, finding) in about.into_iter().enumerate() {
        if at == 0 {
            tell.heading("findings", SECTION, heading::FINDINGS);
        }
        let name = format!("finding:{}", finding.id);
        tell.press(&name, 2., Piece::Finding(finding));
    }
    tell.items("keeps", heading::INVARIANTS, &planned.invariants, false);
    tell.items("scope", heading::SCOPE, &planned.scope, true);

    let shapes = &read.plan.shapes;
    for (at, used) in planned.uses.iter().enumerate() {
        if at == 0 {
            tell.heading("uses", SECTION, heading::USES);
        }
        let name = format!("uses:{at}");
        match shapes.iter().find(|shape| shape.name == *used) {
            Some(shape) => a_shape(tell, desk, on, &name, shape),
            None => tell.code(&name, 4., Voice::Body, used.clone()),
        }
    }
    let owns = shapes.iter().filter(|shape| shape.owner == planned.id);
    for (at, shape) in owns.enumerate() {
        if at == 0 {
            tell.heading("shapes", SECTION, heading::SHAPES);
        }
        a_shape(tell, desk, on, &format!("shape:{at}"), shape);
    }
    said(tell, "for", heading::NOTES, planned.notes.as_slice());
}

/// The proof in one line, which opens the rest. It opens by itself for a line of it somebody
/// points at and for a note on it, until a person folds it.
fn folded_proof(
    tell: &mut Telling,
    desk: &mut Desk,
    on: &OnPlan,
    read: &RunPlan,
    planned: &PlanStep,
) {
    let Some(first) = proves_of(planned, read).into_iter().next() else {
        return;
    };
    let name = format!("proof:{}", planned.id);
    let row = tell.key(&name);
    let is_of_it = |part: &Part| match part {
        Part::Proof { step } | Part::ProofFile { step, .. } => *step == planned.id,
        _ => false,
    };
    let is_pointed = (tell.screen.pointed()).is_some_and(|at| is_of_it(&at.part));
    let open = tell.is_open(&row, is_pointed || tell.has_notes_where(is_of_it));
    let mut proof = PlanRow::beside(
        on,
        PlanSays::Proof {
            heading: heading::PROOF,
            first: first.proves,
            open,
        },
    );
    let turn = Does::Turn { row, open: !open };
    let presses = Presses::of(&tell.screen.window, on);
    proof.presses = presses.does("proof", heading::PROOF, turn).all();
    let proof = tell.plan_row(&name, proof);
    tell.add(proof.above(SECTION));
    if open {
        what_proves_it(tell, desk, on, read, planned);
    }
}

/// What each check proves, how it was before the work, and the files that tell.
pub(super) fn what_proves_it(
    tell: &mut Telling,
    desk: &mut Desk,
    on: &OnPlan,
    read: &RunPlan,
    planned: &PlanStep,
) {
    let of = &planned.id;
    let checks = Part::Proof { step: of.clone() };
    for ((at, check), number) in proves_of(planned, read).into_iter().enumerate().zip(1..) {
        let name = format!("proves:{of}/{at}");
        let proves = Piece::Item {
            words: check.proves.into(),
            mono: false,
        };
        tell.put(&name, 6., proves);
        tell.inside(UNDER_ITS_WORDS, |tell| {
            let how = format!("{name}/how");
            tell.code(&how, 2., Voice::Soft, check.how);
            if let Some(before) = check.before {
                tell.say(&format!("{name}/before"), 2., Voice::Soft, before);
            }
            let it = Passage {
                start: number,
                end: number,
            };
            tell.notes_on(&name, 4., &checks, Some(it));
        });
    }
    tell.notes_on(&format!("proves:{of}"), 6., &checks, None);
    for (path, text) in proof_files_of(planned, read) {
        let name = format!("proof_file:{of}/{path}");
        tell.code(&name, 8., Voice::Strong, path.to_string());
        let part = Part::ProofFile {
            step: of.clone(),
            path: path.to_string(),
        };
        let name = format!("{name}/code");
        planned_code(tell, desk, &name, &on.document, text, part, path);
    }
}

/// A type or a signature the plan fixes, for its steps to agree on.
fn a_shape(tell: &mut Telling, desk: &mut Desk, on: &OnPlan, name: &str, shape: &PlanShape) {
    let says = format!("`{}` in `{}`", shape.name, shape.file);
    tell.say(name, 6., Voice::Body, says);
    if let Some(code) = &shape.code {
        let part = Part::Shape {
            name: shape.name.clone(),
        };
        let name = format!("{name}/code");
        planned_code(tell, desk, &name, &on.document, code, part, &shape.file);
    }
}
