//! Slack receives only the choices that match the current search and fit one response.
//! An option names its delivery and destination together. A changing catalog cannot shift
//! a saved selection to a different project, even when two workspaces share a project.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use slack_blocks::blocks::Actions;
use slack_blocks::elems::Button;
use slack_blocks::Block;
use yunta_bridge::domain::breakdown::counted;
use yunta_bridge::domain::id::Digest;
use yunta_bridge::domain::workspaces::WorkSubmitParams;

use super::super::{blocks, Told};
use super::{target_key, workspace_only, Destination};

pub(super) const OPEN: &str = "yunta:choose_projects";
pub(super) const CHOOSE: &str = "yunta:projects";
pub(super) const CONFIRM: &str = "yunta:confirm_projects";
pub(super) const RETRY: &str = "yunta:retry_projects";
pub(super) const PROJECTS: &str = "projects";
const REQUEST: &str = "request";
const WORKFLOW: &str = "workflow";

/// Slack accepts at most 100 options per menu response, even if more projects match.
const MENU_LIMIT: usize = 100;
/// Slack limits the visible text of an option to 75 characters.
const OPTION_CHARS: usize = 75;
/// Slack caps the text of a section at 3,000 characters. A markdown block allows more.
const SECTION_CHARS: usize = 3_000;

pub(super) fn button(id: &Digest, text: String, label: &'static str, action: &'static str) -> Told {
    let button = Button::builder()
        .text(label)
        .action_id(action)
        .value(id.as_str().to_owned())
        .build();
    let actions = Actions::builder().element(button).build();
    let blocks = vec![
        blocks::markdown_section_block(text.clone()),
        Block::from(actions),
    ];
    Told { text, blocks }
}

pub(super) fn invite(id: &Digest, count: usize, work: &WorkSubmitParams) -> Told {
    let (available, label) = if workspace_only(work) {
        (
            counted(count, "workspace", "workspaces"),
            "Choose workspaces",
        )
    } else {
        (counted(count, "project", "projects"), "Choose projects")
    };
    let text = format!("You can request work in {available}. {label} and review before sending.");
    button(id, text, label, OPEN)
}

fn plain(text: &str) -> Value {
    json!({"type": "plain_text", "text": text})
}

fn section(text: &str) -> Value {
    json!({"type": "section", "text": plain(text)})
}

fn input(id: &str, label: &str, optional: bool) -> Value {
    json!({
        "type": "input", "label": plain(label), "block_id": id, "optional": optional,
        "element": {"type": "plain_text_input", "action_id": id, "multiline": id == REQUEST},
    })
}

fn summary(work: &WorkSubmitParams) -> Vec<Value> {
    let mut blocks = Vec::new();
    // A mention can be longer than a section. Keep the full request visible for review.
    let mut show = |mut text: &str| {
        while let Some((end, _)) = text.char_indices().nth(SECTION_CHARS) {
            let (part, rest) = text.split_at(end);
            blocks.push(section(part));
            text = rest;
        }
        if !text.is_empty() {
            blocks.push(section(text));
        }
    };
    show(&work.request);
    if !work.workflow.is_empty() {
        show(&format!("Workflow · {}", work.workflow));
    }
    if let Some(operation) = &work.operation {
        show(&format!("Operation · {operation}"));
    }
    blocks
}

pub(super) fn choose(id: &Digest, work: &WorkSubmitParams) -> Value {
    let mut blocks = summary(work);
    let (title, label, search) = if workspace_only(work) {
        (
            "Choose workspaces",
            "Choose one or more workspaces",
            "Search workspaces",
        )
    } else {
        (
            "Choose projects",
            "Choose one or more projects",
            "Search projects or workspaces",
        )
    };
    if work.request.is_empty() {
        blocks.push(input(REQUEST, "What would you like Yunta to do?", false));
    }
    if work.workflow.is_empty() && work.operation.is_none() {
        blocks.push(input(
            WORKFLOW,
            "Workflow (leave blank to use project rules)",
            true,
        ));
    }
    blocks.push(json!({
        "type": "input", "block_id": PROJECTS, "label": plain(label),
        "element": {
            "type": "multi_external_select", "action_id": PROJECTS, "min_query_length": 0,
            "placeholder": plain(search),
        },
    }));
    json!({
        "type": "modal", "callback_id": CHOOSE, "private_metadata": id,
        "title": plain(title), "submit": plain("Review"), "close": plain("Cancel"),
        "blocks": blocks,
    })
}

impl Destination {
    fn name(&self) -> &str {
        match self {
            Self::Workspace(name) => name,
            Self::Project(target) => &target.project,
        }
    }

    fn label(&self) -> String {
        if let Self::Project(target) = self {
            if let Some(workspace) = &target.workspace {
                return format!("{} · {workspace}", target.project);
            }
        }
        self.name().to_owned()
    }
}

pub(super) fn suggestions(id: &Digest, targets: BTreeSet<Destination>, query: &str) -> Value {
    let query = query.trim().to_lowercase();
    let mut matches: Vec<_> = targets
        .into_iter()
        .filter_map(|target| {
            let text = target.label();
            let search = text.to_lowercase();
            search
                .contains(&query)
                .then(|| (target.name().to_lowercase() != query, text, target))
        })
        .collect();
    matches.sort();
    let options: Vec<_> = matches
        .into_iter()
        .take(MENU_LIMIT)
        .map(|(_, text, target)| {
            let label = blocks::truncate_slack_label(&text, OPTION_CHARS);
            json!({"text": plain(&label), "value": target_key(id, &target)})
        })
        .collect();
    json!({"options": options})
}

pub(super) fn read_request(work: &mut WorkSubmitParams, values: &Value) -> Result<(), Value> {
    let read = |field: &str| {
        values
            .get(field)?
            .get(field)?
            .get("value")?
            .as_str()
            .map(str::trim)
    };
    if work.request.is_empty() {
        let Some(text) = read(REQUEST).filter(|text| !text.is_empty()) else {
            return Err(
                json!({"response_action": "errors", "errors": {REQUEST: "Enter a request."}}),
            );
        };
        work.request = text.to_owned();
    }
    if work.workflow.is_empty() && work.operation.is_none() {
        work.workflow = read(WORKFLOW).unwrap_or_default().to_owned();
    }
    Ok(())
}

pub(super) fn selection(
    id: &Digest,
    targets: BTreeSet<Destination>,
    values: &Value,
) -> Option<Vec<Destination>> {
    let selected = values
        .get(PROJECTS)?
        .get(PROJECTS)?
        .get("selected_options")?
        .as_array()?;
    if selected.is_empty() {
        return None;
    }
    let mut allowed: BTreeMap<_, _> = targets
        .into_iter()
        .map(|target| (target_key(id, &target), target))
        .collect();
    selected
        .iter()
        .map(|option| {
            let key = Digest::parse(option.get("value")?.as_str()?).ok()?;
            allowed.remove(&key)
        })
        .collect()
}

pub(super) fn review(metadata: &str, work: &WorkSubmitParams, targets: &[Destination]) -> Value {
    let mut blocks = summary(work);
    let count = targets.len();
    let total = if work.operation.is_some() {
        counted(count, "request", "requests")
    } else {
        counted(count, "run", "runs")
    };
    let scope = if work.operation.is_some() {
        "Each request goes to the operation owner for approval."
    } else {
        "Each project gets its own run. The workflow determines which files it can change."
    };
    blocks.push(section(&format!("Confirm {total}. {scope}")));
    let mut names = String::new();
    for target in targets {
        let line = format!("• {}\n", target.label());
        if names.len() + line.len() > SECTION_CHARS && !names.is_empty() {
            blocks.push(section(names.trim_end()));
            names.clear();
        }
        names.push_str(&line);
    }
    blocks.push(section(names.trim_end()));
    json!({
        "type": "modal", "callback_id": CONFIRM, "private_metadata": metadata,
        "title": plain("Review request"), "submit": plain(&format!("Confirm {total}")),
        "close": plain("Back"), "blocks": blocks,
    })
}

pub(super) fn select_again() -> Value {
    json!({"response_action": "errors", "errors": {
        PROJECTS: "Choose one or more available destinations. Search again to refresh the list."
    }})
}

fn notice(message: &str) -> Value {
    json!({"response_action": "update", "view": {
        "type": "modal", "title": plain("Request unavailable"), "close": plain("Close"),
        "blocks": [section(message)]
    }})
}

pub(super) fn unavailable() -> Value {
    notice("This review is unavailable or already submitted. Check your requests in Yunta.")
}

pub(super) fn changed() -> Value {
    notice("Your account or available destinations changed. Nothing starts. Open a new request.")
}
