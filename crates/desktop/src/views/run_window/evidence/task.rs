//! One task of a plan: how it is proved, what it changes, and what its agent said.

use yunta_domain::document::{Part, TaskItem};
use yunta_domain::id::{Digest, TaskId};
use yunta_protocol::thread::{RunPlan, ThreadTask, ThreadTaskState};
use yunta_protocol::views::FindingView;
use yunta_render::run_window::evidence::{
    finding_is_about, findings_of, proof_files_of, proof_says, proves_of, waits_for, NO_TASK,
};
use yunta_render::run_window::{LineTone, Quoted};

use super::{entries, planned_code, read, Desk};
use crate::views::run_window::piece::{Aside, Piece, Telling, Voice, SECTION};

pub(super) fn task(tell: &mut Telling, desk: &mut Desk, document: &Digest, task: &ThreadTask) {
    let held = tell.screen.shelf.plans.get(document);
    let here = held.and_then(|paper| paper.here.clone());
    let planned = here.as_ref().and_then(|plan| item(plan, &task.id));
    tell.say("proof", 0., Voice::Body, proof_says(task));
    if let Some(why) = planned.and_then(|planned| planned.unproven.clone()) {
        tell.say("unproven", 4., Voice::Soft, why);
    }
    let part = Part::Task {
        task: task.id.clone(),
    };
    tell.notes_on("notes", 8., &part, None);
    let place = Quoted {
        part,
        passage: None,
        document: Some(document.clone()),
        removed: false,
        words: task.title.clone(),
    };
    tell.acts("acts", 10., place);
    if let Some(plan) = read(tell, held, "the plan") {
        match item(&plan, &task.id) {
            Some(planned) => whole(tell, desk, document, &plan, planned),
            None => tell.say("missing", 8., Voice::Soft, NO_TASK),
        }
    }
    if task.sessions.is_empty() {
        return;
    }
    tell.heading("said", SECTION, "What its agent said");
    let last = task.sessions.last();
    for session in &task.sessions {
        let works = task.state == ThreadTaskState::Working && Some(session) == last;
        desk.talks.tell(tell, session, works, 8.);
    }
}

fn item<'a>(plan: &'a RunPlan, task: &TaskId) -> Option<&'a TaskItem> {
    plan.plan.tasks.iter().find(|held| held.id == *task)
}

/// Everything the plan says of the task.
fn whole(tell: &mut Telling, desk: &mut Desk, document: &Digest, plan: &RunPlan, task: &TaskItem) {
    what_proves_it(tell, desk, document, plan, task);
    for (at, change) in task.changes.iter().enumerate() {
        if at == 0 {
            tell.heading("changes", SECTION, "What it changes");
        }
        let name = format!("change:{}", change.at);
        tell.say(&name, 6., Voice::Strong, change.at.clone());
        // A change with no code is quoted by its own words.
        if change.code.is_some() {
            let what = format!("{name}/what");
            tell.say(&what, 2., Voice::Body, change.what.clone());
        }
        let part = Part::Change {
            task: task.id.clone(),
            path: change.at.clone(),
        };
        let code = change.code.as_ref().unwrap_or(&change.what);
        let name = format!("{name}/code");
        planned_code(tell, desk, &name, document, code, part, &change.at);
    }
    let about: Vec<FindingView> = (findings_of(entries(tell.screen)).into_iter())
        .filter(|finding| !finding.settled && finding_is_about(finding, task))
        .cloned()
        .collect();
    for (at, finding) in about.into_iter().enumerate() {
        if at == 0 {
            tell.heading("findings", SECTION, "Findings");
        }
        let name = format!("finding:{}", finding.id);
        tell.press(&name, 2., Piece::Finding(finding));
    }
    let words = |items: &[String]| -> Vec<gpui::SharedString> {
        items.iter().map(|item| item.clone().into()).collect()
    };
    let keeps = words(&task.invariants);
    tell.items("keeps", "What it keeps true", keeps, false);
    tell.items("scope", "Where it may write", words(&task.scope), true);
    tell.items(
        "waits",
        "What it waits for",
        words(&waits_for(task, plan)),
        false,
    );
    tell.items("uses", "What it uses", words(&task.uses), true);
    if let Some(notes) = &task.notes {
        tell.heading("for", SECTION, "For its agent");
        tell.say("for/notes", 4., Voice::Body, notes.clone());
    }
}

fn what_proves_it(
    tell: &mut Telling,
    desk: &mut Desk,
    document: &Digest,
    plan: &RunPlan,
    task: &TaskItem,
) {
    for (at, criterion) in proves_of(task, plan).into_iter().enumerate() {
        if at == 0 {
            tell.heading("proves", SECTION, "What proves it");
        }
        let name = format!("proves/{at}");
        let proves = Piece::Item {
            words: criterion.proves.into(),
            mono: false,
        };
        tell.put(&name, 6., proves);
        let says = [Some(criterion.how), criterion.before];
        let says: Vec<String> = says.into_iter().flatten().collect();
        tell.inside(16., |tell| {
            let piece = Piece::Under {
                tone: LineTone::Plain,
                says: vec![Aside::Words(says.join(" · ").into())],
            };
            tell.put(&format!("{name}/how"), 2., piece);
        });
    }
    for (path, text) in proof_files_of(task, plan) {
        let name = format!("proof:{path}");
        tell.say(&name, 8., Voice::Strong, path.to_string());
        let part = Part::ProofFile {
            task: task.id.clone(),
            path: path.to_string(),
        };
        let name = format!("{name}/code");
        planned_code(tell, desk, &name, document, text, part, path);
    }
}
