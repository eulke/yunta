//! One task of a plan: how it is proved, what it changes, and what its agent said.

use std::collections::BTreeMap;

use yunta_domain::document::{Part, TaskCriterion, TaskItem};
use yunta_domain::id::{Digest, TaskId};
use yunta_protocol::thread::{RunPlan, ThreadTask, ThreadTaskState};
use yunta_protocol::views::{BaseCriterionView, FindingView};
use yunta_render::run_window::Quoted;

use super::{findings, planned_code, read, Desk};
use crate::views::run_window::piece::{short_commit, Piece, Telling, Voice, SECTION};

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
            None => {
                let says = "This plan does not have the task.";
                tell.say("missing", 8., Voice::Soft, says);
            }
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

fn proof_says(task: &ThreadTask) -> String {
    let commit = task.commit.as_deref().map(short_commit);
    match task.proof.as_str() {
        "no proof" => {
            "It has no proof. Nothing but a reader can tell whether it is done.".to_string()
        }
        "with a proof" => {
            "Nobody has judged its proof yet. The task closes when it passes.".to_string()
        }
        "proof fails today" => "Its proof fails today. The task closes when it passes.".to_string(),
        "proof passes" => {
            let since = commit.map(|commit| format!(" since commit {commit}"));
            format!("Its proof passes{}.", since.unwrap_or_default())
        }
        proof => {
            let at = commit.map(|commit| format!(", at commit {commit}"));
            format!("Its {proof}{}.", at.unwrap_or_default())
        }
    }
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
    let about: Vec<FindingView> = (findings(tell.screen).into_iter())
        .filter(|finding| !finding.settled && is_of(finding.location.as_deref(), task))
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
    let titles: BTreeMap<&TaskId, &String> = (plan.plan.tasks.iter())
        .map(|task| (&task.id, &task.title))
        .collect();
    let waits: Vec<String> = (task.depends_on.iter())
        .map(|one| {
            titles
                .get(one)
                .map_or(one.to_string(), |title| (*title).clone())
        })
        .collect();
    let keeps = words(&task.invariants);
    tell.items("keeps", "What it keeps true", keeps, false);
    tell.items("scope", "Where it may write", words(&task.scope), true);
    tell.items("waits", "What it waits for", words(&waits), false);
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
    let judged: Vec<&BaseCriterionView> = (plan.base_criteria.iter())
        .filter(|one| one.task_id == task.id.as_str())
        .collect();
    let mut files: Vec<&String> = Vec::new();
    for (at, criterion) in task.criteria.iter().enumerate() {
        if at == 0 {
            tell.heading("proves", SECTION, "What proves it");
        }
        let name = format!("proves/{at}");
        let (proves, command, proof) = said_by(criterion);
        files.extend(proof);
        tell.put(
            &name,
            6.,
            Piece::Item {
                words: proves.into(),
                mono: false,
            },
        );
        let on_the_base = format!(":c{}", at + 1);
        let on_the_base = (judged.iter())
            .find(|one| one.criterion_id.ends_with(&on_the_base))
            .map(|one| base_says(one));
        let says = [Some(format!("`{command}`")), on_the_base];
        let says: Vec<String> = says.into_iter().flatten().collect();
        tell.inside(16., |tell| {
            let piece = Piece::Under {
                tone: yunta_render::run_window::LineTone::Plain,
                says: vec![crate::views::run_window::piece::Aside::Words(
                    says.join(" · ").replace('`', "").into(),
                )],
            };
            tell.put(&format!("{name}/how"), 2., piece);
        });
    }
    files.extend(judged.iter().flat_map(|one| &one.proof_files));
    let mut shown: Vec<&String> = Vec::new();
    for path in files {
        let Some(text) = plan
            .proof_files
            .get(path)
            .filter(|_| !shown.contains(&path))
        else {
            continue;
        };
        shown.push(path);
        let name = format!("proof:{path}");
        tell.say(&name, 8., Voice::Strong, path.clone());
        let part = Part::ProofFile {
            task: task.id.clone(),
            path: path.clone(),
        };
        let name = format!("{name}/code");
        planned_code(tell, desk, &name, document, text, part, path);
    }
}

/// What a criterion proves, how, and the files that do.
fn said_by(criterion: &TaskCriterion) -> (String, String, &[String]) {
    match criterion {
        TaskCriterion::Cmd {
            cmd, proves, proof, ..
        } => (proves.clone(), cmd.clone(), proof),
        TaskCriterion::Run {
            run, proves, proof, ..
        } => (proves.clone(), run.to_string(), proof),
        TaskCriterion::Gone {
            gone,
            in_glob,
            proves,
        } => (proves.clone(), format!("no {gone} in {in_glob}"), &[]),
    }
}

fn base_says(judged: &BaseCriterionView) -> String {
    let says = match judged.base_status.as_str() {
        "pending" => "Nobody has judged it yet",
        "red" => "Fails before the work",
        "green" => "Passes before the work",
        "skipped" => "Skipped before the work",
        "no_result" => "Gave no result before the work",
        other => other,
    };
    if judged.is_guard {
        format!("{says}, and has to keep passing")
    } else {
        says.to_string()
    }
}

/// Whether a finding is on the task, or on a file it touches.
fn is_of(location: Option<&str>, task: &TaskItem) -> bool {
    let Some(at) = location.map(str::trim).filter(|at| !at.is_empty()) else {
        return false;
    };
    let of_task = at.strip_prefix("task:").unwrap_or(at);
    let rest = of_task.strip_prefix(task.id.as_str());
    if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/'])) {
        return true;
    }
    let is_a_line = |lines: &str| lines.split('-').all(|one| one.parse::<u32>().is_ok());
    let file = match at.rsplit_once(':') {
        Some((file, lines)) if is_a_line(lines) => file,
        _ => at,
    };
    task.changes.iter().any(|change| change.at == file)
        || task.scope.iter().any(|path| path == file)
}
