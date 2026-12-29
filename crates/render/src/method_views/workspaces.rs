//! Surco [`Document`] renderers for workspace catalog, workflow discovery,
//! read-only routing diagnosis, and durable work item responses.
//!
//! Each builder renders strictly the fields present in the caller's authorized
//! protocol response without inferring private workspace, owner, or run details.

use std::collections::BTreeMap;

use surco_core::{Block, Document, IconKind, KeyValueRow, TableRow};
use surco_tokens::Tone;
use yunta_domain::event::RunTarget;
use yunta_domain::mark::{Answerer, Marked};
use yunta_domain::routing::{AutomationRule, WorkDiagnoseResult, WorkspaceWorkflowsResult};
use yunta_domain::visits::visited_again;
use yunta_domain::workspaces::{
    Operation, OperationContract, WorkExplanation, WorkHistoryEntry, WorkItem, WorkRunSummary,
    WorkStatus, Workspace, WorkspaceListResult,
};

use super::core::format_utc_timestamp_ms;
use super::labels::{access_label, diagnosis_mode_label};
use super::truncate_preview;
use crate::blocks::{
    cell_plain, cell_strong, cell_toned, col_left, col_right, headline_doc, kv, kv_block, kv_code,
    note, prose, section, subsection, table_block, titled_doc,
};
use crate::mark::tone_of;
use crate::plan::{build_operation_inputs_block, format_operation_input_key};
use crate::views::{
    run_delivery_conditions_label, run_protected_label, run_read_context_label, run_scope_label,
};

/// Maximum characters displayed for a work item's request summary inside list tables.
const WORK_REQUEST_PREVIEW_LIMIT: usize = 80;

/// Maximum leading hex characters shown when shortening a local repository digest.
const SHORT_DIGEST_LEN: usize = 12;

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn join_or_dash(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

fn short_digest(raw: &str) -> &str {
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    let end = hex.len().min(SHORT_DIGEST_LEN);
    hex.get(..end).unwrap_or(hex)
}

fn short_work_id(raw: &str) -> &str {
    if raw.len() > SHORT_DIGEST_LEN && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        raw.get(..SHORT_DIGEST_LEN).unwrap_or(raw)
    } else {
        raw
    }
}

fn format_workspace_projects(ws: &Workspace) -> String {
    if let Some(access) = &ws.project_access {
        let mut parts = Vec::new();
        for project in &ws.projects {
            if let Some(level) = access.get(project) {
                parts.push(format!("{project} ({})", access_label(*level)));
            } else {
                parts.push(format!("{project} (none)"));
            }
        }
        for (project, level) in access {
            if !ws.projects.iter().any(|p| p == project) {
                parts.push(format!("{project} ({})", access_label(*level)));
            }
        }
        if parts.is_empty() {
            "-".to_string()
        } else {
            parts.join(", ")
        }
    } else {
        join_or_dash(&ws.projects)
    }
}

fn format_workspace_available_ops(ws: &Workspace) -> String {
    if !ws.available_contracts.is_empty() {
        return ws
            .available_contracts
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }
    join_or_dash(&ws.available_operations)
}

fn build_contracts_table(entries: &[(&str, &OperationContract)], include_workspace: bool) -> Block {
    let rows = entries
        .iter()
        .map(|(ws_id, contract)| {
            let mut cells = Vec::new();
            if include_workspace {
                cells.push(cell_plain(*ws_id));
            }
            cells.push(cell_strong(&contract.name));
            cells.push(cell_plain(join_or_dash(&contract.inputs)));
            cells.push(cell_plain(join_or_dash(&contract.outputs)));
            TableRow::new(cells)
        })
        .collect();
    let mut cols = Vec::new();
    if include_workspace {
        cols.push(col_left("Workspace"));
    }
    cols.push(col_left("Operation"));
    cols.push(col_left("Inputs"));
    cols.push(col_left("Outputs"));
    table_block(cols, rows)
}

fn build_published_operations_table(
    entries: &[(&str, &Operation)],
    include_workspace: bool,
) -> Block {
    let rows = entries
        .iter()
        .map(|(ws_id, op)| {
            let mut cells = Vec::new();
            if include_workspace {
                cells.push(cell_plain(*ws_id));
            }
            cells.push(cell_strong(&op.name));
            cells.push(cell_plain(&op.project));
            cells.push(cell_plain(&op.workflow));
            cells.push(cell_plain(join_or_dash(&op.consumers)));
            cells.push(cell_plain(join_or_dash(&op.inputs)));
            cells.push(cell_plain(join_or_dash(&op.outputs)));
            TableRow::new(cells)
        })
        .collect();
    let mut cols = Vec::new();
    if include_workspace {
        cols.push(col_left("Workspace"));
    }
    cols.push(col_left("Operation"));
    cols.push(col_left("Project"));
    cols.push(col_left("Workflow"));
    cols.push(col_left("Consumers"));
    cols.push(col_left("Inputs"));
    cols.push(col_left("Outputs"));
    table_block(cols, rows)
}

/// What a rule asks for beside its pattern, each label and each fact.
fn format_rule_conditions(rule: &AutomationRule) -> String {
    let labels = rule.conditions.labels.iter();
    let labels = labels.map(|label| format!("label: {label}"));
    let facts = rule.conditions.facts.iter();
    let facts = facts.map(|(name, value)| format!("{name}: {value}"));
    join_or_dash(&labels.chain(facts).collect::<Vec<_>>())
}

/// What a rule leaves out comes from whoever asks.
const AS_ASKED: &str = "as asked";

fn build_automations_table(entries: &[(&str, &AutomationRule)], include_workspace: bool) -> Block {
    let rows = entries
        .iter()
        .map(|(ws_id, rule)| {
            let mut cells = Vec::new();
            if include_workspace {
                cells.push(cell_plain(*ws_id));
            }
            cells.push(cell_strong(&rule.id));
            let source = rule.source.as_ref();
            cells.push(cell_plain(source.map_or("any", |source| source.as_str())));
            cells.push(cell_plain(&rule.pattern));
            cells.push(cell_plain(format_rule_conditions(rule)));
            cells.push(cell_plain(rule.project.as_deref().unwrap_or(AS_ASKED)));
            cells.push(cell_plain(rule.workflow.as_deref().unwrap_or(AS_ASKED)));
            let (tone, state) = if rule.enabled {
                (Tone::Success, "enabled")
            } else {
                (Tone::Muted, "disabled")
            };
            cells.push(cell_toned(tone, state));
            TableRow::new(cells)
        })
        .collect();
    let mut cols = Vec::new();
    if include_workspace {
        cols.push(col_left("Workspace"));
    }
    cols.push(col_left("Rule"));
    cols.push(col_left("Source"));
    cols.push(col_left("Pattern"));
    cols.push(col_left("Conditions"));
    cols.push(col_left("Project"));
    cols.push(col_left("Workflow"));
    cols.push(col_left("State"));
    table_block(cols, rows)
}

/// Renders whether the server enforces workspace grants (`yunta workspace enabled`).
#[must_use]
pub fn render_workspace_enabled(enabled: bool) -> Document {
    let (tone, icon, state) = if enabled {
        (Tone::Success, Some(IconKind::Check), "enabled")
    } else {
        (Tone::Muted, None, "disabled")
    };
    headline_doc(tone, icon, "Workspace access", state)
        .with(kv_block(vec![kv("enforced", yes_no(enabled))]))
}

/// Renders visible workspaces with effective grants and public operation contracts
/// (`yunta workspace list`).
#[must_use]
pub fn render_workspace_list(res: &WorkspaceListResult) -> Document {
    let mut doc =
        titled_doc("Workspaces").with(kv_block(vec![kv("can manage", yes_no(res.can_manage))]));
    if res.items.is_empty() {
        return doc.with(prose("No visible workspaces."));
    }

    let has_org = res.items.iter().any(|w| w.organization.is_some());
    let rows = res
        .items
        .iter()
        .map(|ws| {
            let mut cells = vec![cell_strong(&ws.id), cell_plain(&ws.name)];
            if has_org {
                cells.push(cell_plain(ws.organization.as_deref().unwrap_or("-")));
            }
            cells.push(cell_plain(ws.revision.to_string()));
            cells.push(cell_plain(format_workspace_projects(ws)));
            cells.push(cell_plain(format_workspace_available_ops(ws)));
            TableRow::new(cells)
        })
        .collect();
    let mut cols = vec![col_left("ID"), col_left("Name")];
    if has_org {
        cols.push(col_left("Organization"));
    }
    cols.push(col_right("Rev"));
    cols.push(col_left("Projects"));
    cols.push(col_left("Operations"));
    doc = doc.with(table_block(cols, rows));

    let contracts: Vec<(&str, &OperationContract)> = res
        .items
        .iter()
        .flat_map(|ws| {
            ws.available_contracts
                .iter()
                .map(move |c| (ws.id.as_str(), c))
        })
        .collect();
    if !contracts.is_empty() {
        doc = doc.with(section(
            "Available operation contracts",
            vec![build_contracts_table(&contracts, true)],
        ));
    }

    let published: Vec<(&str, &Operation)> = res
        .items
        .iter()
        .flat_map(|ws| ws.operations.iter().map(move |op| (ws.id.as_str(), op)))
        .collect();
    if !published.is_empty() {
        doc = doc.with(section(
            "Published operations",
            vec![build_published_operations_table(&published, true)],
        ));
    }

    let automations: Vec<(&str, &AutomationRule)> = res
        .items
        .iter()
        .flat_map(|ws| ws.automations.iter().map(move |r| (ws.id.as_str(), r)))
        .collect();
    if !automations.is_empty() {
        doc = doc.with(section(
            "Automation rules",
            vec![build_automations_table(&automations, true)],
        ));
    }

    doc
}

/// Renders one saved workspace (`yunta workspace save`).
#[must_use]
pub fn render_workspace(ws: &Workspace) -> Document {
    let mut facts = vec![
        kv_code("id", &ws.id),
        kv("name", &ws.name),
        kv_code("revision", ws.revision.to_string()),
    ];
    if let Some(org) = &ws.organization {
        facts.push(kv_code("organization", org));
    }
    facts.push(kv("projects", format_workspace_projects(ws)));
    if let Some(can_manage) = ws.can_manage {
        facts.push(kv("can manage", yes_no(can_manage)));
    }
    if let Some(can_configure) = ws.can_configure {
        facts.push(kv("can configure", yes_no(can_configure)));
    }
    if !ws.administrators.is_empty() {
        facts.push(kv("administrators", ws.administrators.join(", ")));
    }
    if !ws.knowledge.is_empty() {
        facts.push(kv("knowledge", ws.knowledge.join(", ")));
    }
    if ws.available_contracts.is_empty() && !ws.available_operations.is_empty() {
        facts.push(kv(
            "available operations",
            ws.available_operations.join(", "),
        ));
    }

    let mut doc = headline_doc(
        Tone::Success,
        Some(IconKind::Check),
        "Workspace saved",
        &ws.id,
    )
    .with(kv_block(facts));

    if !ws.members.is_empty() {
        let rows = ws
            .members
            .iter()
            .map(|m| {
                TableRow::new(vec![
                    cell_strong(&m.subject),
                    cell_plain(&m.project),
                    cell_plain(access_label(m.access)),
                ])
            })
            .collect();
        let cols = vec![col_left("Subject"), col_left("Project"), col_left("Access")];
        doc = doc.with(section("Members", vec![table_block(cols, rows)]));
    }

    if !ws.available_contracts.is_empty() {
        let entries: Vec<(&str, &OperationContract)> = ws
            .available_contracts
            .iter()
            .map(|c| (ws.id.as_str(), c))
            .collect();
        doc = doc.with(section(
            "Available operation contracts",
            vec![build_contracts_table(&entries, false)],
        ));
    }

    if !ws.operations.is_empty() {
        let entries: Vec<(&str, &Operation)> = ws
            .operations
            .iter()
            .map(|op| (ws.id.as_str(), op))
            .collect();
        doc = doc.with(section(
            "Published operations",
            vec![build_published_operations_table(&entries, false)],
        ));
    }

    if !ws.automations.is_empty() {
        let entries: Vec<(&str, &AutomationRule)> =
            ws.automations.iter().map(|r| (ws.id.as_str(), r)).collect();
        doc = doc.with(section(
            "Automation rules",
            vec![build_automations_table(&entries, false)],
        ));
    }

    doc
}

/// Renders authorized workflows installed in a workspace (`yunta workspace workflows <ws>`).
#[must_use]
pub fn render_workspace_workflows(res: &WorkspaceWorkflowsResult) -> Document {
    let title = if res.workspace.trim().is_empty() {
        "Workspace workflows".to_string()
    } else {
        format!("Workspace workflows ({})", res.workspace)
    };
    let mut doc = titled_doc(title);
    if !res.workspace.trim().is_empty() {
        doc = doc.with(kv_block(vec![kv_code("workspace", &res.workspace)]));
    }
    if res.items.is_empty() {
        return doc.with(prose(
            "No authorized workflows available in this workspace.",
        ));
    }
    let rows = res
        .items
        .iter()
        .map(|entry| {
            let desc = if entry.description.trim().is_empty() {
                "-"
            } else {
                entry.description.as_str()
            };
            TableRow::new(vec![
                cell_strong(&entry.project),
                cell_strong(&entry.workflow),
                cell_plain(access_label(entry.access)),
                cell_toned(
                    if entry.can_run {
                        Tone::Success
                    } else {
                        Tone::Muted
                    },
                    yes_no(entry.can_run),
                ),
                cell_plain(desc),
            ])
        })
        .collect();
    doc.with(table_block(
        vec![
            col_left("Project"),
            col_left("Workflow"),
            col_left("Access"),
            col_left("Runnable"),
            col_left("Description"),
        ],
        rows,
    ))
}

/// Renders read-only routing diagnosis suggestions and confirmation requirements
/// (`yunta work diagnose <workspace> <request>`).
#[must_use]
pub fn render_work_diagnose(res: &WorkDiagnoseResult) -> Document {
    let title = if res.workspace.trim().is_empty() {
        "Work diagnosis".to_string()
    } else {
        format!("Work diagnosis ({})", res.workspace)
    };
    let mut doc =
        headline_doc(Tone::Info, None, title, diagnosis_mode_label(res.mode)).with(kv_block(vec![
            kv_code("workspace", &res.workspace),
            kv("mode", diagnosis_mode_label(res.mode)),
            kv("read only", yes_no(res.read_only)),
            kv("requires confirmation", yes_no(res.requires_confirmation)),
        ]));
    if let Some(summary) = res.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        doc = doc.with(prose(summary));
    } else if res.requires_confirmation && !res.suggestions.is_empty() {
        doc = doc.with(note(
            "Read-only diagnosis: review and confirm a project and workflow before starting a run.",
        ));
    }
    if res.suggestions.is_empty() {
        return doc.with(prose(
            "No authorized project and workflow suggestions matched this request.",
        ));
    }
    let rows = res
        .suggestions
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let mut detail = format!("score {}", s.score);
            if let Some(rule) = s.matched_rule.as_deref().filter(|r| !r.is_empty()) {
                detail.push_str(&format!(" · rule {rule}"));
            }
            if !s.reason.trim().is_empty() {
                detail.push_str(&format!(" · {}", s.reason.trim()));
            }
            kv(
                format!("{}. {} / {}", idx + 1, s.project, s.workflow),
                detail,
            )
        })
        .collect();
    doc.with(section("Suggestions", vec![kv_block(rows)]))
}

fn has_work_detail(item: &WorkItem) -> bool {
    item.explanation.is_some()
        || !item.history.is_empty()
        || !item.runs.is_empty()
        || item.preview.is_some()
}

fn format_outputs_inline(outputs: &BTreeMap<String, String>) -> String {
    outputs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_work_destination(item: &WorkItem) -> String {
    let mut parts = Vec::new();
    if let Some(project) = &item.project {
        parts.push(project.clone());
    } else if !item.choices.is_empty() {
        let mut choice_text = format!("choices: {}", item.choices.join(", "));
        if let Some(suggested) = &item.suggested_project {
            choice_text.push_str(&format!(" (suggested: {suggested})"));
        }
        parts.push(choice_text);
    }
    if !item.workflow.trim().is_empty() {
        parts.push(item.workflow.clone());
    }
    if let Some(op) = &item.operation {
        parts.push(format!("operation:{op}"));
    }
    if let Some(init_id) = &item.initiative_id {
        if item.workflow != *init_id {
            parts.push(format!("initiative:{init_id}"));
        } else if parts.len() == 1 {
            if let Some(first) = parts.first_mut() {
                *first = format!("initiative:{init_id}");
            }
        }
    }
    let mut base = if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(" / ")
    };
    if let Some(run_id) = &item.run_id {
        base.push_str(&format!(" (run {})", run_id.as_str()));
    }
    if !item.outputs.is_empty() {
        base.push_str(&format!(" [{}]", format_outputs_inline(&item.outputs)));
    }
    base
}

fn build_run_destination_rows(target: &RunTarget) -> Vec<KeyValueRow> {
    let mut rows = Vec::new();
    if let Some(ws) = &target.workspace {
        rows.push(kv_code("workspace", ws));
    }
    rows.push(kv_code("project", &target.project_id));
    match &target.repository {
        Some(repo) => rows.push(kv_code("repository", repo)),
        None => rows.push(kv_code(
            "repository",
            format!("local ({})", short_digest(target.repository_id.as_str())),
        )),
    }
    rows.push(kv_code("repository id", target.repository_id.as_str()));
    if let Some(wi) = &target.work_item {
        rows.push(kv_code("work item", wi));
    }
    if let Some(read_ctx) = run_read_context_label(target) {
        rows.push(kv("read context", read_ctx));
    }
    rows.push(kv("write scope", run_scope_label(target)));
    if let Some(protected) = run_protected_label(target) {
        rows.push(kv_code("protected paths", protected));
    }
    if let Some(delivery) = run_delivery_conditions_label(target) {
        rows.push(kv("delivery conditions", delivery));
    }
    rows
}

fn build_explanation_section(exp: &WorkExplanation) -> Block {
    let mut rows = vec![
        kv("audience", &exp.audience),
        kv("origin", &exp.origin),
        kv("decision", &exp.decision),
    ];
    if let Some(access) = exp.current_access {
        rows.push(kv("current access", access_label(access)));
    }
    if !exp.granted_projects.is_empty() {
        rows.push(kv("granted projects", exp.granted_projects.join(", ")));
    }
    if let Some(rev) = exp.revision {
        rows.push(kv_code("item revision", rev.to_string()));
    }
    if let Some(cat_rev) = exp.catalog_revision {
        rows.push(kv_code("catalog revision", cat_rev.to_string()));
    }
    section("Explanation", vec![kv_block(rows)])
}

fn format_run_stage_label(run: &WorkRunSummary) -> String {
    let base = match (&run.stage_id, &run.relation) {
        (Some(stage), Some(rel)) if rel != "initiative_stage" => format!("{stage} ({rel})"),
        (Some(stage), _) => stage.clone(),
        (None, Some(rel)) => rel.clone(),
        (None, None) => "-".to_string(),
    };
    match run.visit.and_then(visited_again) {
        Some(again) => format!("{base}, {again}"),
        None => base,
    }
}

fn build_runs_section(runs: &[WorkRunSummary]) -> Block {
    let has_stage = runs
        .iter()
        .any(|r| r.stage_id.is_some() || r.relation.is_some());
    let rows = runs
        .iter()
        .map(|r| {
            let state = Answerer::Unknown.word_of(&r.status);
            let state = match r.outcome {
                Some(outcome) => format!("{state} ({})", outcome.word()),
                None => state.to_string(),
            };
            let mut cells = vec![
                cell_strong(r.run_id.as_str()),
                cell_plain(&r.project),
                cell_plain(&r.workflow),
            ];
            if has_stage {
                cells.push(cell_plain(format_run_stage_label(r)));
            }
            cells.push(cell_toned(tone_of(r.status.mark()), state));
            TableRow::new(cells)
        })
        .collect();
    let mut cols = vec![col_left("Run"), col_left("Project"), col_left("Workflow")];
    if has_stage {
        cols.push(col_left("Stage"));
    }
    cols.push(col_left("State"));
    let mut children = vec![table_block(cols, rows)];

    let mut link_rows = Vec::new();
    let multi = runs.len() > 1;
    for r in runs {
        let prefix = if multi {
            r.stage_id
                .clone()
                .unwrap_or_else(|| r.run_id.short_id().to_string())
        } else {
            String::new()
        };
        let label = |name: &str| {
            if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix} {name}")
            }
        };
        match (r.pr_number, &r.pr_url) {
            (Some(num), Some(url)) => {
                link_rows.push(kv(label("pull request"), format!("#{num} {url}")));
            }
            (None, Some(url)) => link_rows.push(kv_code(label("pull request"), url)),
            (Some(num), None) => link_rows.push(kv(label("pull request"), format!("#{num}"))),
            (None, None) => {}
        }
        if let Some(sha) = &r.merge_sha {
            link_rows.push(kv_code(label("merge sha"), sha));
        }
        if let Some(verified) = r.verified {
            link_rows.push(kv(
                label("delivery verified"),
                if verified { "yes" } else { "no" },
            ));
        }
        if let Some(receipt) = &r.receipt {
            link_rows.push(kv_code(label("receipt"), receipt.as_str()));
        }
    }
    if !link_rows.is_empty() {
        children.push(kv_block(link_rows));
    }

    section("Runs", children)
}

fn format_history_detail(ev: &WorkHistoryEntry) -> String {
    let summary = ev.summary.as_deref().map(str::trim).unwrap_or("");
    let mut refs = Vec::new();
    if let Some(actor) = ev.actor.as_deref().filter(|s| !s.is_empty()) {
        if !summary.contains(actor) {
            refs.push(format!("actor={actor}"));
        }
    }
    if let Some(project) = ev.project.as_deref().filter(|s| !s.is_empty()) {
        if !summary.contains(project) {
            refs.push(format!("project={project}"));
        }
    }
    if let Some(workflow) = ev.workflow.as_deref().filter(|s| !s.is_empty()) {
        if !summary.contains(workflow) {
            refs.push(format!("workflow={workflow}"));
        }
    }
    if let Some(op) = ev.operation.as_deref().filter(|s| !s.is_empty()) {
        if !summary.contains(op) {
            refs.push(format!("operation={op}"));
        }
    }
    if let Some(stage) = ev.stage_id.as_deref().filter(|s| !s.is_empty()) {
        if !summary.contains(stage) {
            refs.push(format!("stage={stage}"));
        }
    }
    if let Some(run_id) = &ev.run_id {
        if !summary.contains(run_id.as_str()) {
            refs.push(format!("run={}", run_id.as_str()));
        }
    }
    if let Some(init_id) = ev.initiative_id.as_deref().filter(|s| !s.is_empty()) {
        if !summary.contains(init_id) {
            refs.push(format!("initiative={init_id}"));
        }
    }
    match (summary.is_empty(), refs.is_empty()) {
        (true, true) => "-".to_string(),
        (false, true) => summary.to_string(),
        (true, false) => refs.join(", "),
        (false, false) => format!("{summary} ({})", refs.join(", ")),
    }
}

fn build_history_section(history: &[WorkHistoryEntry]) -> Block {
    let rows = history
        .iter()
        .map(|ev| {
            let mut parts = vec![format!("[{}]", Answerer::Unknown.word_of(&ev.status))];
            if let Some(ts) = ev.at_ms {
                parts.push(format_utc_timestamp_ms(ts));
            }
            let detail = format_history_detail(ev);
            if detail != "-" {
                parts.push(detail);
            }
            kv(format!("r{} {}", ev.revision, ev.kind), parts.join(" · "))
        })
        .collect();
    section("History", vec![kv_block(rows)])
}

/// How a work item stands, for a reader who can respond to it or cannot.
fn work_word(item: &WorkItem) -> &'static str {
    Answerer::of(Some(item.can_respond)).word_of(&item.status)
}

fn work_item_body_blocks(item: &WorkItem) -> Vec<Block> {
    let mut blocks = Vec::new();
    if !item.request.trim().is_empty() {
        blocks.push(prose(&item.request));
    }

    let mut facts = vec![
        kv_code("id", &item.id),
        kv_code("workspace", &item.workspace),
        kv("status", work_word(item)),
        kv("actor", &item.actor),
    ];
    if let Some(source) = &item.source {
        facts.push(kv("source", source.as_str()));
    }
    if let Some(reference) = &item.external_ref {
        facts.push(kv_code("reference", reference));
    }
    if let Some(project) = &item.project {
        facts.push(kv_code("project", project));
    }
    if !item.workflow.trim().is_empty() {
        facts.push(kv_code("workflow", &item.workflow));
    }
    if let Some(op) = &item.operation {
        facts.push(kv_code("operation", op));
    }
    if let Some(init_id) = &item.initiative_id {
        facts.push(kv_code("initiative", init_id));
    }
    if let Some(run_id) = &item.run_id {
        facts.push(kv_code("run", run_id.as_str()));
    }
    if let Some(suggested) = &item.suggested_project {
        facts.push(kv_code("suggested project", suggested));
    }
    if !item.choices.is_empty() {
        facts.push(kv("choices", item.choices.join(", ")));
    }
    facts.push(kv("can respond", yes_no(item.can_respond)));
    blocks.push(kv_block(facts));

    if !item.operation_inputs.is_empty() {
        blocks.push(build_operation_inputs_block(&item.operation_inputs));
    }

    if item.can_respond {
        let hint = match item.status {
            WorkStatus::NeedsSelection if !item.choices.is_empty() => Some(format!(
                "Select a project: `yunta work respond {} select --project <project>`",
                item.id
            )),
            WorkStatus::Ready => Some(format!(
                "Confirm to start: `yunta work respond {} start`",
                item.id
            )),
            WorkStatus::Requested => Some(format!(
                "Respond to handoff: `yunta work respond {} accept` or `decline`",
                item.id
            )),
            _ => None,
        };
        if let Some(text) = hint {
            blocks.push(note(text));
        }
    }

    if let Some(preview) = &item.preview {
        blocks.push(section(
            "Run destination",
            vec![kv_block(build_run_destination_rows(preview))],
        ));
    }
    if !item.outputs.is_empty() {
        let rows = item.outputs.iter().map(|(k, v)| kv_code(k, v)).collect();
        blocks.push(section("Outputs", vec![kv_block(rows)]));
    }
    if let Some(exp) = &item.explanation {
        blocks.push(build_explanation_section(exp));
    }
    if !item.runs.is_empty() {
        blocks.push(build_runs_section(&item.runs));
    }
    if !item.history.is_empty() {
        blocks.push(build_history_section(&item.history));
    }
    blocks
}

/// Renders one work item with actionable choices, destination preview, explanation,
/// related runs, outputs, and chronological history (`yunta work submit|respond|show`).
#[must_use]
pub fn render_work_item(item: &WorkItem) -> Document {
    let mut doc = headline_doc(
        tone_of(item.status.mark()),
        None,
        format!("Work item {}", short_work_id(&item.id)),
        work_word(item),
    );
    for block in work_item_body_blocks(item) {
        doc = doc.with(block);
    }
    doc
}

/// Renders visible work items (`yunta work list`) or delegates a single enriched detail
/// query (`yunta work show <id>`) directly to [`render_work_item`].
#[must_use]
pub fn render_work_list(items: &[WorkItem]) -> Document {
    if items.is_empty() {
        return titled_doc("Work items").with(prose("No visible work items."));
    }
    if let [only] = items {
        if has_work_detail(only) {
            return render_work_item(only);
        }
    }
    let mut doc = titled_doc("Work items");
    for item in items {
        let heading = format!("{} [{}]", short_work_id(&item.id), work_word(item));
        if has_work_detail(item) {
            doc = doc.with(subsection(
                tone_of(item.status.mark()),
                heading,
                work_item_body_blocks(item),
            ));
            continue;
        }
        let mut rows = vec![
            kv_code("id", &item.id),
            kv_code("workspace", &item.workspace),
            kv("destination", format_work_destination(item)),
        ];
        if item.can_respond {
            // by hand: what a person can do next
            let action = match item.status {
                WorkStatus::NeedsSelection if !item.choices.is_empty() => "select project",
                WorkStatus::Ready => "confirm start",
                WorkStatus::Requested => "accept or decline",
                _ => "respond",
            };
            rows.push(kv("action", action));
        }
        if !item.operation_inputs.is_empty() {
            let keys = item
                .operation_inputs
                .keys()
                .map(|k| format_operation_input_key(k))
                .collect::<Vec<_>>()
                .join(", ");
            rows.push(kv(
                "operation inputs",
                format!("{keys} (inspect with `yunta work show {}`)", item.id),
            ));
        }
        if !item.request.trim().is_empty() {
            rows.push(kv(
                "request",
                truncate_preview(&item.request, WORK_REQUEST_PREVIEW_LIMIT),
            ));
        }
        doc = doc.with(subsection(
            tone_of(item.status.mark()),
            heading,
            vec![kv_block(rows)],
        ));
    }
    doc
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{json, Value};
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_domain::config::ReadMode;
    use yunta_domain::event::{RunOutcome, RunStatus, RunTarget};
    use yunta_domain::id::{Digest, ProjectId, RunId, Timestamp};
    use yunta_domain::ingestion::WorkItemSource;
    use yunta_domain::initiative::{
        InitiativeStageRuntime, InitiativeStageStatus, InitiativeState, InitiativeView,
    };
    use yunta_domain::routing::{
        AutomationRule, DiagnosisMode, WorkDiagnoseResult, WorkDiagnosisSuggestion,
        WorkspaceWorkflowEntry, WorkspaceWorkflowsResult,
    };
    use yunta_domain::workspaces::{
        Access, Member, Operation, OperationContract, WorkExplanation, WorkHistoryEntry, WorkItem,
        WorkRunSummary, WorkStatus, Workspace, WorkspaceListResult,
    };
    use yunta_protocol::methods::Method;
    use yunta_protocol::views::Page;

    use crate::method_views::{self, render_initiative};
    use crate::plan::card::Reading;

    /// No page of a workspace says when it is read.
    fn render_method_result(method: Method, val: &Value) -> Option<surco_core::Document> {
        method_views::render_method_result(method, val, Reading::at(Timestamp::example()))
    }

    fn render_method_typed(method: Method, val: &Value) -> Option<surco_core::Document> {
        method_views::render_method_typed(method, val, Reading::at(Timestamp::example()))
    }

    fn render_plain(doc: &surco_core::Document, width: u16, glyphs: GlyphSet) -> String {
        Terminal::new(width, Theme::dark(), ColorDepth::Plain, glyphs, false).draw(doc)
    }

    fn sample_workspace(admin_view: bool) -> Workspace {
        Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            revision: 4,
            organization: Some("acme".into()),
            projects: if admin_view {
                vec!["shop".into(), "billing".into()]
            } else {
                vec!["shop".into()]
            },
            members: if admin_view {
                vec![Member {
                    subject: "alice".into(),
                    project: "shop".into(),
                    access: Access::Approve,
                }]
            } else {
                vec![]
            },
            administrators: if admin_view {
                vec!["team:platform".into()]
            } else {
                vec![]
            },
            knowledge: vec!["handbook".into()],
            operations: if admin_view {
                vec![Operation {
                    name: "refund-audit".into(),
                    project: "billing".into(),
                    workflow: "yunta/audit".into(),
                    consumers: vec!["support".into()],
                    inputs: vec!["invoice-id".into()],
                    outputs: vec!["audit-ref".into()],
                }]
            } else {
                vec![]
            },
            automations: if admin_view {
                let rule = |id: &str, workflow: Option<&str>, conditions: serde_json::Value| {
                    AutomationRule {
                        id: id.into(),
                        source: Some("chat".parse().unwrap()),
                        pattern: "checkout*".into(),
                        project: Some("shop".into()),
                        workflow: workflow.map(Into::into),
                        enabled: true,
                        conditions: serde_json::from_value(conditions).unwrap(),
                    }
                };
                vec![
                    rule(
                        "urgent-checkout",
                        Some("yunta/fix"),
                        json!({"labels": ["urgent"]}),
                    ),
                    rule("checkout-room", None, json!({"facts": {"room": "R99"}})),
                ]
            } else {
                vec![]
            },
            available_operations: vec!["reconcile".into()],
            available_contracts: vec![OperationContract {
                name: "reconcile".into(),
                inputs: vec!["order-id".into()],
                outputs: vec!["ledger-ref".into()],
            }],
            can_manage: Some(admin_view),
            can_configure: Some(admin_view),
            project_access: Some(if admin_view {
                BTreeMap::from([("shop".into(), Access::Approve)])
            } else {
                BTreeMap::from([("shop".into(), Access::Run)])
            }),
        }
    }

    #[test]
    fn workspace_list_and_save_render_named_grants_contracts_and_narrowed_views() {
        let admin_list = WorkspaceListResult {
            items: vec![sample_workspace(true)],
            can_manage: true,
        };
        let list_val = serde_json::to_value(&admin_list).unwrap();
        let doc = render_method_typed(Method::WorkspaceList, &list_val)
            .expect("WorkspaceList must use typed renderer");
        let text = render_plain(&doc, 120, GlyphSet::Unicode);
        let narrow = render_plain(&doc, 80, GlyphSet::Ascii);
        assert!(
            !text.contains("1 items"),
            "workspace list must not fall back to count-only output:\n{text}"
        );
        for needle in [
            "checkout",
            "Checkout",
            "acme",
            "shop (approve)",
            "billing (none)",
            "reconcile",
            "order-id",
            "ledger-ref",
            "refund-audit",
            "yunta/audit",
            "urgent-checkout",
            "checkout*",
            "label: urgent",
            "checkout-room",
            "room: R99",
            "as asked",
        ] {
            assert!(text.contains(needle), "missing `{needle}` in:\n{text}");
        }
        assert!(narrow.contains("checkout"), "narrow output:\n{narrow}");
        assert!(narrow.contains("reconcile"), "narrow output:\n{narrow}");

        // Narrowed non-admin view must not render admin-only sections or fabricate private details.
        let narrowed_list = WorkspaceListResult {
            items: vec![sample_workspace(false)],
            can_manage: false,
        };
        let narrowed_doc = render_method_typed(
            Method::WorkspaceList,
            &serde_json::to_value(&narrowed_list).unwrap(),
        )
        .unwrap();
        let narrowed_text = render_plain(&narrowed_doc, 120, GlyphSet::Ascii);
        assert!(narrowed_text.contains("shop (run)"), "{narrowed_text}");
        assert!(narrowed_text.contains("reconcile"), "{narrowed_text}");
        assert!(narrowed_text.contains("order-id"), "{narrowed_text}");
        assert!(narrowed_text.contains("ledger-ref"), "{narrowed_text}");
        assert!(
            !narrowed_text.contains("Published operations"),
            "{narrowed_text}"
        );
        assert!(
            !narrowed_text.contains("Automation rules"),
            "{narrowed_text}"
        );
        assert!(!narrowed_text.contains("billing"), "{narrowed_text}");

        // Workspace save renders members, rules, contracts, and grants.
        let save_doc = render_method_typed(
            Method::WorkspaceSave,
            &serde_json::to_value(sample_workspace(true)).unwrap(),
        )
        .unwrap();
        let save_text = render_plain(&save_doc, 120, GlyphSet::Unicode);
        for needle in [
            "Workspace saved",
            "checkout",
            "alice",
            "checkout-room",
            "team:platform",
            "handbook",
            "reconcile",
            "order-id",
            "ledger-ref",
        ] {
            assert!(
                save_text.contains(needle),
                "missing `{needle}` in:\n{save_text}"
            );
        }

        // Empty list, WorkspaceEnabled, and WorkspaceRemove render cleanly.
        let empty = WorkspaceListResult {
            items: vec![],
            can_manage: false,
        };
        let empty_text = render_plain(
            &render_method_result(
                Method::WorkspaceList,
                &serde_json::to_value(&empty).unwrap(),
            )
            .unwrap(),
            80,
            GlyphSet::Ascii,
        );
        assert!(
            empty_text.contains("No visible workspaces."),
            "{empty_text}"
        );

        let enabled_text = render_plain(
            &render_method_typed(Method::WorkspaceEnabled, &json!(true)).unwrap(),
            80,
            GlyphSet::Ascii,
        );
        assert!(enabled_text.contains("enabled"), "{enabled_text}");
        assert!(enabled_text.contains("yes"), "{enabled_text}");

        let remove_text = render_plain(
            &render_method_typed(
                Method::WorkspaceRemove,
                &json!({ "ok": true, "detail": "removed checkout" }),
            )
            .unwrap(),
            80,
            GlyphSet::Ascii,
        );
        assert!(remove_text.contains("Workspace removed"), "{remove_text}");
        assert!(remove_text.contains("removed checkout"), "{remove_text}");
    }

    #[test]
    fn workspace_workflows_and_work_diagnose_render_actionable_values_not_counts() {
        let workflows = WorkspaceWorkflowsResult {
            workspace: "checkout".into(),
            items: vec![
                WorkspaceWorkflowEntry {
                    project: "shop".into(),
                    workflow: "yunta/fix".into(),
                    description: "Repair failing checkout tests".into(),
                    access: Access::Run,
                    can_run: true,
                },
                WorkspaceWorkflowEntry {
                    project: "billing".into(),
                    workflow: "yunta/audit".into(),
                    description: "Inspect ledger diffs".into(),
                    access: Access::Read,
                    can_run: false,
                },
            ],
        };
        let wf_doc = render_method_typed(
            Method::WorkspaceWorkflows,
            &serde_json::to_value(&workflows).unwrap(),
        )
        .unwrap();
        let wf_text = render_plain(&wf_doc, 120, GlyphSet::Unicode);
        assert!(!wf_text.contains("2 items"), "{wf_text}");
        for needle in [
            "checkout",
            "shop",
            "yunta/fix",
            "run",
            "yes",
            "Repair failing checkout tests",
            "billing",
            "yunta/audit",
            "read",
            "no",
        ] {
            assert!(
                wf_text.contains(needle),
                "missing `{needle}` in:\n{wf_text}"
            );
        }

        let empty_wf = WorkspaceWorkflowsResult {
            workspace: "checkout".into(),
            items: vec![],
        };
        let empty_wf_text = render_plain(
            &render_method_typed(
                Method::WorkspaceWorkflows,
                &serde_json::to_value(&empty_wf).unwrap(),
            )
            .unwrap(),
            80,
            GlyphSet::Ascii,
        );
        assert!(
            empty_wf_text.contains("No authorized workflows available"),
            "{empty_wf_text}"
        );

        let diag = WorkDiagnoseResult {
            workspace: "checkout".into(),
            mode: DiagnosisMode::Deterministic,
            read_only: true,
            requires_confirmation: true,
            suggestions: vec![
                WorkDiagnosisSuggestion {
                    project: "shop".into(),
                    workflow: "yunta/fix".into(),
                    reason: "request mentions project `shop`; matches rule `urgent-checkout`".into(),
                    score: 85,
                    matched_rule: Some("urgent-checkout".into()),
                },
                WorkDiagnosisSuggestion {
                    project: "billing".into(),
                    workflow: "yunta/audit".into(),
                    reason: "matches workflow and project context (ledger)".into(),
                    score: 14,
                    matched_rule: None,
                },
            ],
            summary: Some(
                "Ranked 2 authorized suggestions deterministically. Review and confirm before starting a run."
                    .into(),
            ),
        };
        let diag_doc =
            render_method_typed(Method::WorkDiagnose, &serde_json::to_value(&diag).unwrap())
                .unwrap();
        let diag_text = render_plain(&diag_doc, 120, GlyphSet::Unicode);
        let diag_narrow = render_plain(&diag_doc, 80, GlyphSet::Ascii);
        assert!(!diag_text.contains("2 items"), "{diag_text}");
        for needle in [
            "checkout",
            "deterministic",
            "requires confirmation",
            "yes",
            "shop",
            "yunta/fix",
            "85",
            "urgent-checkout",
            "request mentions project `shop`",
            "billing",
            "yunta/audit",
            "Review and confirm before starting a run.",
        ] {
            assert!(
                diag_text.contains(needle),
                "missing `{needle}` in:\n{diag_text}"
            );
        }
        assert!(diag_narrow.contains("urgent-checkout"), "{diag_narrow}");
        assert!(diag_narrow.contains("billing"), "{diag_narrow}");

        let empty_diag = WorkDiagnoseResult {
            workspace: "checkout".into(),
            mode: DiagnosisMode::Deterministic,
            read_only: true,
            requires_confirmation: true,
            suggestions: vec![],
            summary: None,
        };
        let empty_diag_text = render_plain(
            &render_method_typed(
                Method::WorkDiagnose,
                &serde_json::to_value(&empty_diag).unwrap(),
            )
            .unwrap(),
            80,
            GlyphSet::Ascii,
        );
        assert!(
            empty_diag_text.contains("No authorized project and workflow suggestions"),
            "{empty_diag_text}"
        );
    }

    #[test]
    fn work_list_submit_respond_and_show_render_choices_preview_explanation_history_runs_and_outputs(
    ) {
        let run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let receipt_digest = Digest::example();

        let hex_id = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let pending_item = WorkItem {
            id: hex_id.into(),
            suggested_project: Some("shop".into()),
            preview: None,
            initiative_id: None,
            source: Some(WorkItemSource::Workspace),
            external_ref: None,
            workspace: "checkout".into(),
            request: "Fix shop cart totals".into(),
            workflow: "yunta/fix".into(),
            project: None,
            operation: None,
            choices: vec!["api".into(), "shop".into()],
            actor: "alice".into(),
            status: WorkStatus::NeedsSelection,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: None,
        };

        let handoff_item = WorkItem {
            id: "work-op-2".into(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: Some(WorkItemSource::Workspace),
            external_ref: None,
            workspace: "checkout".into(),
            request: "Reconcile order 42".into(),
            workflow: String::new(),
            project: Some("shop".into()),
            operation: Some("reconcile".into()),
            choices: vec![],
            actor: "alice".into(),
            status: WorkStatus::Finished,
            run_id: None,
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("ledger-ref".into(), "LEDGER-42".into())]),
            history: vec![],
            runs: vec![],
            explanation: None,
        };

        // WorkList with 2 items renders full copyable IDs and named values even at 80 cols.
        let list_page = Page {
            items: vec![pending_item.clone(), handoff_item],
            next_cursor: None,
        };
        let list_doc =
            render_method_typed(Method::WorkList, &serde_json::to_value(&list_page).unwrap())
                .unwrap();
        let list_text = render_plain(&list_doc, 80, GlyphSet::Ascii);
        assert!(!list_text.contains("2 items"), "{list_text}");
        for needle in [
            hex_id,
            "checkout",
            "choices: api, shop",
            "suggested: shop",
            "yunta/fix",
            "[needs you]",
            "select project",
            "work-op-2",
            "operation:reconcile",
            "ledger-ref=LEDGER-42",
        ] {
            assert!(
                list_text.contains(needle),
                "missing `{needle}` in:\n{list_text}"
            );
        }

        // WorkSubmit renders actionable selection choices and next-step command.
        let submit_doc = render_method_typed(
            Method::WorkSubmit,
            &serde_json::to_value(&pending_item).unwrap(),
        )
        .unwrap();
        let submit_text = render_plain(&submit_doc, 100, GlyphSet::Ascii);
        let submit_flat = submit_text.split_whitespace().collect::<Vec<_>>().join(" ");
        let expected_cmd = format!("yunta work respond {hex_id} select --project");
        for needle in [
            hex_id,
            "api, shop",
            "suggested project",
            "shop",
            expected_cmd.as_str(),
        ] {
            assert!(
                submit_flat.contains(needle),
                "missing `{needle}` in:\n{submit_text}"
            );
        }

        // WorkRespond (Ready) with RunTarget preview renders destination/repo/scope details.
        let ready_item = WorkItem {
            id: "work-ready-1".into(),
            suggested_project: None,
            preview: Some(RunTarget {
                project_id: "shop".into(),
                repository_id: ProjectId::example(),
                repository: Some("acme/shop".into()),
                workspace: Some("checkout".into()),
                work_item: Some("work-ready-1".into()),
                read_mode: Some(ReadMode::Allowlist),
                read_paths: vec!["src/**".into()],
                knowledge_sources: vec!["handbook".into()],
                writable_paths: vec!["src/cart/**".into()],
                dynamic_scope: false,
                protected_paths: vec![".yunta".into()],
                delivery_conditions: vec!["pull_request (-> main)".into()],
                changed_paths: vec![],
                rejected_paths: vec![],
            }),
            initiative_id: None,
            source: Some(WorkItemSource::Workspace),
            external_ref: None,
            workspace: "checkout".into(),
            request: "Fix shop cart totals".into(),
            workflow: "yunta/fix".into(),
            project: Some("shop".into()),
            operation: None,
            choices: vec![],
            actor: "alice".into(),
            status: WorkStatus::Ready,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: None,
        };
        let respond_doc = render_method_typed(
            Method::WorkRespond,
            &serde_json::to_value(&ready_item).unwrap(),
        )
        .unwrap();
        let respond_text = render_plain(&respond_doc, 100, GlyphSet::Unicode);
        for needle in [
            "Run destination",
            "acme/shop",
            ProjectId::example().as_str(),
            "handbook",
            "src/cart/**",
            ".yunta",
            "pull_request (-> main)",
            "yunta work respond work-ready-1 start",
        ] {
            assert!(
                respond_text.contains(needle),
                "missing `{needle}` in:\n{respond_text}"
            );
        }

        // Single enriched WorkList (`yunta work show <id>`) renders full explanation, history,
        // runs with delivery & receipt links, and outputs.
        let detailed = WorkItem {
            id: "work-detail-9".into(),
            suggested_project: None,
            preview: None,
            initiative_id: Some("rollout-q1".into()),
            source: Some("chat".parse().unwrap()),
            external_ref: Some("chat:R99/18".into()),
            workspace: "checkout".into(),
            request: "Ship rollout-q1 across shop".into(),
            workflow: "yunta/fix".into(),
            project: Some("shop".into()),
            operation: Some("reconcile".into()),
            choices: vec![],
            actor: "alice".into(),
            status: WorkStatus::Finished,
            run_id: Some(run_id.clone()),
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("ledger-ref".into(), "LEDGER-99".into())]),
            explanation: Some(WorkExplanation {
                audience: "requester".into(),
                origin: "Submitted from `chat` in workspace `checkout`.".into(),
                decision: "Resolved to project `shop` via explicit selection.".into(),
                current_access: Some(Access::Run),
                catalog_revision: Some(7),
                revision: Some(3),
                granted_projects: vec!["shop".into()],
            }),
            runs: vec![WorkRunSummary {
                run_id: run_id.clone(),
                project: "shop".into(),
                workflow: "yunta/fix".into(),
                status: RunStatus::Finished,
                outcome: Some(RunOutcome::Delivered),
                relation: Some("initiative_stage".into()),
                stage_id: Some("ship".into()),
                visit: Some(2),
                pr_url: Some("https://github.com/acme/shop/pull/42".into()),
                pr_number: Some(42),
                merge_sha: Some("deadbeef1234".into()),
                receipt: Some(receipt_digest.clone()),
                verified: Some(true),
            }],
            history: vec![
                WorkHistoryEntry {
                    revision: 1,
                    status: WorkStatus::Requested,
                    kind: "submitted".into(),
                    at_ms: Some(1_700_000_000_000),
                    actor: Some("alice".into()),
                    summary: Some("Submitted request for published operation `reconcile`.".into()),
                    project: Some("shop".into()),
                    workflow: None,
                    operation: Some("reconcile".into()),
                    stage_id: Some("pay".into()),
                    run_id: None,
                    initiative_id: Some("rollout-q1".into()),
                    catalog_revision: Some(7),
                },
                WorkHistoryEntry {
                    revision: 2,
                    status: WorkStatus::Finished,
                    kind: "run_finished".into(),
                    at_ms: Some(1_700_000_060_000),
                    actor: None,
                    summary: Some("Stage completed.".into()),
                    project: Some("shop".into()),
                    workflow: Some("yunta/fix".into()),
                    operation: None,
                    stage_id: Some("ship".into()),
                    run_id: Some(run_id.clone()),
                    initiative_id: Some("rollout-q1".into()),
                    catalog_revision: Some(7),
                },
            ],
        };
        let show_page = Page {
            items: vec![detailed],
            next_cursor: None,
        };
        let show_doc =
            render_method_typed(Method::WorkList, &serde_json::to_value(&show_page).unwrap())
                .unwrap();
        let show_text = render_plain(&show_doc, 120, GlyphSet::Ascii);
        let show_narrow = render_plain(&show_doc, 80, GlyphSet::Ascii);
        let show_md = surco_markdown::page(&show_doc);
        assert!(!show_text.contains("1 items"), "{show_text}");
        assert!(show_text.contains("Work item work-detail-9"), "{show_text}");
        assert!(show_narrow.contains("stage=pay"), "{show_narrow}");
        for needle in [
            "work-detail-9",
            "rollout-q1",
            "Outputs",
            "ledger-ref",
            "LEDGER-99",
            "Explanation",
            "requester",
            "Submitted from `chat`",
            "chat:R99/18",
            "Resolved to project `shop`",
            "current access",
            "granted projects",
            "Runs",
            run_id.as_str(),
            "ship, 2nd visit",
            "finished (delivered)",
            "#42 https://github.com/acme/shop/pull/42",
            "deadbeef1234",
            receipt_digest.as_str(),
            "History",
            "2023-11-14T22:13:20Z",
            "submitted",
            "run_finished",
            "stage=pay",
        ] {
            assert!(
                show_text.contains(needle),
                "missing `{needle}` in:\n{show_text}"
            );
            assert!(
                show_md.contains(needle),
                "missing `{needle}` in md:\n{show_md}"
            );
        }

        // Empty WorkList renders cleanly.
        let empty_work = Page::<WorkItem> {
            items: vec![],
            next_cursor: None,
        };
        let empty_text = render_plain(
            &render_method_typed(
                Method::WorkList,
                &serde_json::to_value(&empty_work).unwrap(),
            )
            .unwrap(),
            80,
            GlyphSet::Ascii,
        );
        assert!(
            empty_text.contains("No visible work items."),
            "{empty_text}"
        );
    }

    #[test]
    fn render_initiative_shows_operation_stage_name_state_outputs_and_missing_workflow_placeholder()
    {
        let view = InitiativeView {
            id: "op-rollout".into(),
            description: "Coordinate private payment reconciliation".into(),
            state: InitiativeState::Running,
            stages: vec![
                InitiativeStageRuntime {
                    id: "pay".into(),
                    project_id: "shop".into(),
                    workflow: String::new(),
                    operation: Some("reconcile".into()),
                    status: InitiativeStageStatus::Running,
                    visit: 1,
                    run_id: None,
                    work_item_id: Some("handoff-work-1".into()),
                    operation_status: Some(WorkStatus::Requested),
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::from([("ledger-ref".into(), "LEDGER-42".into())]),
                    failure_reason: None,
                },
                InitiativeStageRuntime {
                    id: "ship".into(),
                    project_id: "shop".into(),
                    workflow: "yunta/review".into(),
                    operation: None,
                    status: InitiativeStageStatus::Pending,
                    visit: 1,
                    run_id: None,
                    work_item_id: None,
                    operation_status: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::new(),
                    failure_reason: None,
                },
                InitiativeStageRuntime {
                    id: "broken".into(),
                    project_id: "shop".into(),
                    workflow: String::new(),
                    operation: None,
                    status: InitiativeStageStatus::Failed,
                    visit: 1,
                    run_id: None,
                    work_item_id: None,
                    operation_status: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                    outputs: BTreeMap::new(),
                    failure_reason: Some("workflow reference missing".into()),
                },
            ],
            updated_at_ms: 1_700_000_000_000,
        };

        let doc = render_initiative(&view);
        let text = render_plain(&doc, 120, GlyphSet::Unicode);
        let narrow = render_plain(&doc, 80, GlyphSet::Ascii);
        for needle in [
            "Initiative op-rollout",
            "pay",
            "operation: reconcile",
            "running (operation: waiting for an answer)",
            "ship",
            "yunta/review",
            "broken",
            "handoff-work-1",
            "LEDGER-42",
            "workflow reference missing",
        ] {
            assert!(text.contains(needle), "missing `{needle}` in:\n{text}");
        }
        // Broken stage with missing workflow must render `-` instead of a blank cell.
        let broken_line = text
            .lines()
            .find(|l| l.contains("broken") && l.contains("failed"))
            .expect("broken stage row must appear");
        assert!(
            broken_line.contains(" - "),
            "missing workflow stage must show `-` placeholder, got: {broken_line}"
        );
        // Must not fabricate private owner run/repo details on the consumer operation stage.
        assert!(!text.contains("pay run"), "{text}");
        assert!(narrow.contains("operation: reconcile"), "{narrow}");
    }

    #[test]
    fn work_show_renders_unclipped_quoted_operation_inputs_and_list_avoids_clipping_values() {
        let long_tail = "LONG_VALUE_TAIL_MARKER";
        let long_val = format!("PREFIX_{}_{long_tail}", "z".repeat(160));
        let owner_inputs = BTreeMap::from([
            ("order-id".to_string(), "42".to_string()),
            (
                "customer-note".to_string(),
                "refund\r\n\x1b]2;evil\x07\u{202e}now".to_string(),
            ),
            ("long-ref".to_string(), long_val.clone()),
        ]);

        let owner_detail = WorkItem {
            id: "work-owner-9".into(),
            suggested_project: None,
            preview: None,
            initiative_id: Some("rollout-pay".into()),
            source: Some(WorkItemSource::Workspace),
            external_ref: None,
            workspace: "payments".into(),
            request: "Reconcile order 42".into(),
            workflow: "check-order".into(),
            project: Some("ledger".into()),
            operation: Some("reconcile".into()),
            choices: vec![],
            actor: "alice".into(),
            status: WorkStatus::Requested,
            run_id: None,
            can_respond: true,
            operation_inputs: owner_inputs.clone(),
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: Some(WorkExplanation {
                audience: "owner".into(),
                origin: "Submitted from workspace `checkout`.".into(),
                decision: "Awaiting owner approval.".into(),
                current_access: Some(Access::Approve),
                catalog_revision: Some(3),
                revision: Some(1),
                granted_projects: vec!["ledger".into()],
            }),
        };

        let show_page = Page {
            items: vec![owner_detail.clone()],
            next_cursor: None,
        };
        let show_doc =
            render_method_typed(Method::WorkList, &serde_json::to_value(&show_page).unwrap())
                .unwrap();
        let show_term = render_plain(&show_doc, 80, GlyphSet::Ascii);
        let show_md = surco_markdown::page(&show_doc);

        let inputs_pos = show_term
            .find("Operation inputs")
            .expect("Operation inputs must render on work show");
        let respond_pos = show_term
            .find("Respond to handoff")
            .expect("Respond to handoff hint must render");
        assert!(
            inputs_pos < respond_pos,
            "Operation inputs must appear before accept/decline hint:\n{show_term}"
        );
        assert!(
            !show_term.contains('\x1b')
                && !show_term.contains('\x07')
                && !show_term.contains('\u{202e}'),
            "raw control/bidi bytes must never leak:\n{show_term}"
        );

        let joined_term: String = show_term.lines().map(str::trim).collect();
        for needle in [
            "order-id = \"42\"",
            "customer-note = \"refund\\r\\n\\u{1b}]2;evil\\u{7}\\u{202e}now\"",
            long_tail,
            &format!("\"{long_val}\""),
        ] {
            assert!(
                joined_term.contains(needle),
                "missing `{needle}` in wrapped work show output:\n{show_term}"
            );
        }
        for md_needle in [
            "`order-id` = `\"42\"`",
            "`customer-note` = `\"refund\\r\\n\\u{1b}]2;evil\\u{7}\\u{202e}now\"`",
            &format!("`long-ref` = `\"{long_val}\"`"),
        ] {
            assert!(
                show_md.contains(md_needle),
                "missing `{md_needle}` in work show markdown:\n{show_md}"
            );
        }

        let mut without_inputs = owner_detail.clone();
        without_inputs.operation_inputs.clear();
        let without_doc = super::render_work_item(&without_inputs);
        let without_term = render_plain(&without_doc, 80, GlyphSet::Ascii);
        assert!(
            !without_term.contains("Operation inputs"),
            "empty operation_inputs must not render section:\n{without_term}"
        );

        let mut summary_with_inputs = owner_detail;
        summary_with_inputs.explanation = None;
        let mut summary_without_inputs = without_inputs;
        summary_without_inputs.id = "work-plain-2".into();
        summary_without_inputs.explanation = None;
        let list_page = Page {
            items: vec![summary_with_inputs, summary_without_inputs],
            next_cursor: None,
        };
        let list_doc =
            render_method_typed(Method::WorkList, &serde_json::to_value(&list_page).unwrap())
                .unwrap();
        let list_term = render_plain(&list_doc, 100, GlyphSet::Ascii);
        assert!(
            list_term.contains("operation inputs")
                && list_term.contains("customer-note, long-ref, order-id")
                && list_term.contains("yunta work show work-owner-9"),
            "work list summary should list keys and direct operator to work show:\n{list_term}"
        );
        assert!(
            !list_term.contains("PREFIX_zzzz"),
            "work list summary must not inline or clip raw operation input values:\n{list_term}"
        );
    }
}
