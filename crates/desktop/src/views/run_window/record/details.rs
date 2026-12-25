//! Where the run works, what it may touch, and who controls it.

use gpui::SharedString;
use yunta_domain::config::ReadMode;
use yunta_domain::id::Timestamp;
use yunta_protocol::views::{RunTargetView, RunView};
use yunta_render::run_window::WritingBox;

use crate::views::run_window::piece::{Does, NamedValue, Telling};

pub(super) fn details(tell: &mut Telling, run: &RunView) {
    let target = run.target.as_ref();
    let decides = (run.decisions.iter()).any(|held| held.open && held.can_resolve != Some(false));
    let mut values: Vec<NamedValue> = Vec::new();
    let mut add = |name: &'static str, value: Option<String>, mono: bool| {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return;
        };
        let value = NamedValue::new(name, value);
        values.push(if mono { value.mono() } else { value });
    };
    let project = target.map(|target| target.project_id.clone());
    add("Project", project.or_else(|| run.project.clone()), false);
    let workspace = target.and_then(|target| target.workspace.clone());
    add("Workspace", workspace, false);
    let repository = target.map(|target| {
        (target.repository.clone()).unwrap_or_else(|| target.repository_id.to_string())
    });
    add("Repository", repository, false);
    let work_item = target.and_then(|target| target.work_item.clone());
    add("Work item", work_item, false);
    add("Workflow", Some(run.workflow.clone()), false);
    add("Branch", run.branch.clone(), true);
    add("Base", Some(run.base_sha.clone()), true);
    add("Commit", Some(run.head_commit.clone()), true);
    add("Run", Some(run.id.to_string()), true);
    add("Revision", Some(run.revision.to_string()), false);
    let writes = may_write(tell);
    let control = if writes {
        "You can control this run"
    } else {
        "You can read this run"
    };
    add("Control", Some(control.to_string()), false);
    let signs = if decides && writes {
        "You can answer the ones that wait"
    } else {
        "An approver of the project signs them"
    };
    add("Decisions", Some(signs.to_string()), false);
    add("Reads", target.map(reads_say), false);
    add("Writes", target.map(writes_say), false);
    tell.values("facts", 12., values);
    let copy = Does::Copy(run.id.to_string());
    tell.buttons("copy", 10., vec![("Copy run id".into(), copy)]);
    if let Some(target) = target {
        let paths = |paths: &[String]| -> Vec<SharedString> {
            paths.iter().map(|path| path.clone().into()).collect()
        };
        let protected = paths(&target.protected_paths);
        tell.items("protected", "Protected paths", protected, true);
        let conditions = paths(&target.delivery_conditions);
        tell.items("conditions", "Delivery conditions", conditions, false);
    }
    audited(tell, run);
}

/// Whether the reader may do more than read it.
fn may_write(tell: &Telling) -> bool {
    // The clock moves what the box says, never whether there is one.
    let now = Timestamp::from_millis(0);
    !matches!(tell.screen.window.writing_box(now), WritingBox::ReadOnly(_))
}

/// What the run changed and what it was refused, as the audit saw it.
pub(super) fn audited(tell: &mut Telling, run: &RunView) {
    let Some(target) = &run.target else {
        return;
    };
    let said = |paths: &[String]| -> Vec<SharedString> {
        paths.iter().map(|path| path.clone().into()).collect()
    };
    let changed = said(&target.changed_paths);
    tell.items("audited", "Paths it audited", changed, true);
    let rejected = said(&target.rejected_paths);
    tell.items("rejected", "Attempts it rejected", rejected, true);
}

fn reads_say(target: &RunTargetView) -> String {
    let mut parts = target.read_paths.clone();
    if !target.knowledge_sources.is_empty() {
        let sources = target.knowledge_sources.join(", ");
        parts.push(format!("knowledge: {sources}"));
    }
    let mode = match target.read_mode {
        None => return parts.join(", "),
        Some(ReadMode::Open) => "open",
        Some(ReadMode::PrivateHome) => "private home",
        Some(ReadMode::Allowlist) => "allowlist",
    };
    let says = if parts.is_empty() {
        "The repository".to_string()
    } else {
        parts.join(", ")
    };
    format!("{says} ({mode})")
}

fn writes_say(target: &RunTargetView) -> String {
    let paths = target.writable_paths.join(", ");
    match (paths.is_empty(), target.dynamic_scope) {
        (true, true) => "Chosen as it runs".to_string(),
        (true, false) => "Nothing".to_string(),
        (false, true) => format!("{paths}, and paths chosen as it runs"),
        (false, false) => paths,
    }
}
