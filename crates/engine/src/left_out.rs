//! What a run did not do as its plans say, for whoever decides on the change it made: the steps a
//! person left out, at the gate that shows the change and in the pull request, and the files no plan
//! names, in the pull request.

use std::collections::BTreeSet;

use yunta_domain::event::{Event, EventBody, TaskRef};
use yunta_domain::id::{Digest, NodePath, TaskId};
use yunta_domain::plan::card::DiffersRow;
use yunta_domain::plan::telling::were_left_out;
use yunta_domain::plan::work::PlanWork;
use yunta_domain::plan::PlanDocument;

use crate::projection::ReadBlob;

/// `Steps 7 and 8 were left out.`, a sentence for each time somebody left one out. `None` when
/// everything in the plans is done, or still to do.
pub(crate) fn steps_left_out(events: &[Event], read: ReadBlob<'_>) -> Option<String> {
    let left_out = events.iter().filter_map(|event| match &event.body {
        EventBody::TaskLeftOut { task, .. } => Some(task),
        _ => None,
    });
    let says = left_out.filter_map(|task| {
        let plan = plan_in_force(events, task, read)?;
        let work = PlanWork::logged(&plan, &task.node, task.plan, events);
        let undone = work.undone_without(&task.task);
        Some(format!("{}.", were_left_out(&plan, &undone)))
    });
    let says: Vec<String> = says.collect();
    (!says.is_empty()).then(|| says.join(" "))
}

/// `Not in the plan:` and a line for each of `rows`: who changed the file, what it was and why. `None`
/// when the plan names all that changed.
pub(crate) fn files_not_in_the_plan(rows: &[DiffersRow]) -> Option<String> {
    let lines = rows
        .iter()
        .map(|row| format!("- {}. {}", row.what, row.why));
    let lines: Vec<String> = lines.collect();
    (!lines.is_empty()).then(|| format!("Not in the plan:\n\n{}", lines.join("\n")))
}

/// The steps of `plan`, read from `document`, that nobody does at `node` any more: the ones a
/// person left out, and all that wait for them.
pub(crate) fn steps_nobody_does(
    events: &[Event],
    node: &NodePath,
    plan: &PlanDocument,
    document: &Digest,
) -> BTreeSet<TaskId> {
    let handed_in = events.iter().rev().find_map(|event| match &event.body {
        EventBody::DocumentAccepted { digest, .. } if digest == document => Some(event.seq),
        _ => None,
    });
    handed_in.map_or_else(BTreeSet::new, |accepted| {
        PlanWork::logged(plan, node, accepted, events).left_undone()
    })
}

/// The plan `task` is a step of. `None` once its author wrote another in its place.
fn plan_in_force(events: &[Event], task: &TaskRef, read: ReadBlob<'_>) -> Option<PlanDocument> {
    let accepted = events.iter().find(|event| event.seq == task.plan)?;
    let EventBody::DocumentAccepted {
        node,
        output,
        digest,
        ..
    } = &accepted.body
    else {
        return None;
    };
    let replaced = events.iter().any(|event| {
        matches!(
            &event.body,
            EventBody::DocumentAccepted { node: author, output: to, .. }
                if event.seq > task.plan && author == node && to == output
        )
    });
    let plan = (!replaced).then(|| read(digest))??;
    serde_json::from_slice(&plan).ok()
}
