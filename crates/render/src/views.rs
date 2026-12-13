//! Single human-facing prose glossary and [`Doc`] builders for every protocol view.
//!
//! All CLI commands, MCP Markdown summaries, receipts, and interactive screens
//! obtain their prose from this module so wording never drifts across interfaces.

use surco_core::components::{
    Cell, Column, Fields, Fix, Heading, Holds, Note as SurcoNote, Problem, Prose, Row, Section,
    Severity, Table,
};
use surco_core::diagram::Diagram;
use surco_core::{Doc, Line, Mark, Tone};
use yunta_domain::document::Receipt;
use yunta_domain::event::{DecisionKind, RunOutcome, RunStatus, StopReason};
use yunta_domain::id::RunId;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::{
    DaemonStatusView, PackSummary, PreflightReport, ProviderStatusView, RunView, StatsView,
    VerifyReport, WorkflowCheckView, WorkflowGraphView, WorkflowSourceView, WorkflowSummaryView,
};

use crate::method_views::workflow_place_label;
use crate::pieces::{plowed_step, NodeRow, NodeRows, Ribbon, RunEntry, Runs};

pub use crate::method_views::{render_doctor_report, render_method_result, render_run_node_status};

/// Renders a single [`RunView`] as a status page with ribbon, node map, open
/// decisions, delivery verdicts, pull request, and usage facts.
#[must_use]
pub fn render_run_status(run: &RunView) -> Doc {
    render_run_status_selected(run, None)
}

/// Renders a single [`RunView`] with an optional highlighted `selected_node`
/// index in its route table.
#[must_use]
pub fn render_run_status_selected(run: &RunView, selected_node: Option<usize>) -> Doc {
    let status_tone = status_tone(run.status);
    let done_nodes = run
        .route
        .nodes
        .iter()
        .filter(|n| n.status == "done" || n.status == "finished")
        .count();
    let total_nodes = run.route.nodes.len();
    let mut doc = Doc::new().with(Ribbon {
        title: format!("run {} ({})", run.id.short_id(), run.workflow),
        state: run_status_label(run.status).to_string(),
        tone: status_tone,
        edge: format!("{done_nodes}/{total_nodes}"),
    });

    if let Some(req) = &run.request {
        doc = doc.with(Prose::new(req));
    }

    let mut facts = Fields::new()
        .push_if("id", run.id.as_str())
        .push_if("base", &run.base_sha)
        .push_if("head", &run.head_commit)
        .push_if("revision", run.revision.to_string())
        .push_if(
            "tokens",
            format!(
                "{} weighted ({:.0}% cache hit)",
                run.usage.weighted_tokens,
                run.usage.cache_hit_rate * 100.0
            ),
        );
    if let Some(branch) = &run.branch {
        facts = facts.push_if("branch", branch);
    }
    if let Some(reason) = &run.stop_reason {
        facts = facts.push_if("stopped", stop_reason_label(reason));
    }
    if let Some(outcome) = &run.outcome {
        facts = facts.push_if("outcome", run_outcome_label(*outcome));
    }
    if let Some(pr) = &run.pull_request {
        facts = facts.push_if(
            "pull request",
            format!("#{} ({}) {}", pr.number, pr.state, pr.url),
        );
    }
    if let Some(receipt) = &run.receipt {
        facts = facts.push_if("receipt", receipt.as_str());
    }
    doc = doc.with(facts);

    if !run.route.nodes.is_empty() {
        let rows = run
            .route
            .nodes
            .iter()
            .enumerate()
            .map(|(idx, n)| {
                let state = if !n.in_walk {
                    n.excluded_reason
                        .clone()
                        .unwrap_or_else(|| "outside walk".to_string())
                } else {
                    n.status.clone()
                };
                let tone = match n.status.as_str() {
                    "done" | "finished" => Tone::Done,
                    "running" => Tone::Running,
                    "failed" => Tone::Failed,
                    "waiting" => Tone::NeedsYou,
                    "parked" => Tone::Caution,
                    _ => Tone::Muted,
                };
                NodeRow {
                    id: n.path.as_str().to_string(),
                    status: state,
                    tone,
                    elapsed: format!("visit {}", n.visits),
                    pointed: selected_node == Some(idx),
                }
            })
            .collect();
        doc = doc.with(Heading::new("Route")).with(NodeRows { rows });
    }

    let open_decisions: Vec<_> = run.decisions.iter().filter(|d| d.open).collect();
    if !open_decisions.is_empty() {
        let mut sec = Section::new(Line::new().push(Tone::Caution, "Waiting decisions"));
        for d in open_decisions {
            sec = sec.with(SurcoNote::new(format!(
                "{} ({} on {}, {} notes)",
                d.id.as_str(),
                decision_kind_label(d.kind),
                d.node.as_str(),
                d.note_count
            )));
        }
        doc = doc.with(sec);
    }

    if !run.delivery.is_empty() {
        let mut sec = Section::new(Line::new().push(Tone::Strong, "Delivery judgment"));
        for d in &run.delivery {
            let verdict = if d.passed { "passed" } else { "failed" };
            sec = sec.with(SurcoNote::new(format!(
                "{}: {verdict} ({} passed, {} failed; clone {}ms, commands {}ms)",
                d.commit, d.passed_checks, d.failed_checks, d.clone_ms, d.command_ms
            )));
        }
        doc = doc.with(sec);
    }

    doc
}

/// Returns `runs` in the canonical visual grouping order (`needs you`, `running`, `stopped`, `finished / closed`).
#[must_use]
pub fn ordered_runs(runs: &[RunView]) -> Vec<&RunView> {
    let mut out = Vec::with_capacity(runs.len());
    out.extend(runs.iter().filter(|r| r.status == RunStatus::Waiting));
    out.extend(runs.iter().filter(|r| r.status == RunStatus::Running));
    out.extend(runs.iter().filter(|r| r.status == RunStatus::Stopped));
    out.extend(
        runs.iter()
            .filter(|r| matches!(r.status, RunStatus::Finished | RunStatus::Closed)),
    );
    out
}

/// Returns non-empty run groups in the exact `(group_idx, entry_idx)` order rendered by [`Runs`].
#[must_use]
pub fn grouped_runs(runs: &[RunView]) -> Vec<Vec<&RunView>> {
    let mut needs_you = Vec::new();
    let mut active = Vec::new();
    let mut stopped = Vec::new();
    let mut finalized = Vec::new();
    for run in ordered_runs(runs) {
        match run.status {
            RunStatus::Waiting => needs_you.push(run),
            RunStatus::Running => active.push(run),
            RunStatus::Stopped => stopped.push(run),
            RunStatus::Finished | RunStatus::Closed => finalized.push(run),
        }
    }
    let mut groups = Vec::new();
    if !needs_you.is_empty() {
        groups.push(needs_you);
    }
    if !active.is_empty() {
        groups.push(active);
    }
    if !stopped.is_empty() {
        groups.push(stopped);
    }
    if !finalized.is_empty() {
        groups.push(finalized);
    }
    groups
}

/// Renders a list of runs grouped by attention state using [`Runs`].
#[must_use]
pub fn render_run_list(runs: &[RunView]) -> Doc {
    render_run_list_selected(runs, None)
}

/// Renders a list of runs grouped by attention state using [`Runs`], highlighting
/// the entry matching `selected_id` when present.
#[must_use]
pub fn render_run_list_selected(runs: &[RunView], selected_id: Option<&RunId>) -> Doc {
    if runs.is_empty() {
        return Doc::new().with(Prose::new("No runs recorded."));
    }
    let mut needs_you = Vec::new();
    let mut active = Vec::new();
    let mut stopped = Vec::new();
    let mut finalized = Vec::new();

    for run in ordered_runs(runs) {
        let entry = RunEntry {
            handle: run.id.short_id().to_string(),
            mode: run.workflow.clone(),
            furrow: run
                .route
                .nodes
                .iter()
                .map(|n| {
                    let mark = match n.status.as_str() {
                        "done" | "finished" => Mark::Done,
                        "running" => Mark::Running,
                        "waiting" => Mark::NeedsYou,
                        "failed" => Mark::Failed,
                        _ => Mark::Absent,
                    };
                    plowed_step(mark)
                })
                .collect(),
            summary: run
                .request
                .clone()
                .unwrap_or_else(|| run_status_label(run.status).to_string()),
            age: format!("rev {}", run.revision),
            pointed: selected_id.is_some_and(|id| id == &run.id),
        };
        match run.status {
            RunStatus::Waiting => needs_you.push(entry),
            RunStatus::Running => active.push(entry),
            RunStatus::Stopped => stopped.push(entry),
            RunStatus::Finished | RunStatus::Closed => finalized.push(entry),
        }
    }

    let mut groups = Vec::new();
    if !needs_you.is_empty() {
        groups.push(("needs you".to_string(), needs_you));
    }
    if !active.is_empty() {
        groups.push(("running".to_string(), active));
    }
    if !stopped.is_empty() {
        groups.push(("stopped".to_string(), stopped));
    }
    if !finalized.is_empty() {
        groups.push(("finished / closed".to_string(), finalized));
    }
    Doc::new().with(Runs { groups })
}

/// Renders the discoverable workflows list in aligned columns.
#[must_use]
pub fn render_workflow_list(items: &[WorkflowSummaryView]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No workflows found."));
    }
    let mut table = Table::new(vec![
        Column::new("Workflow", Holds::Id),
        Column::new("Layer", Holds::Words),
        Column::new("Nodes", Holds::Figure),
        Column::new("Description", Holds::Prose),
    ]);
    for wf in items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &wf.name),
            Cell::toned(Tone::Muted, workflow_place_label(&wf.place)),
            Cell::plain(wf.node_count.to_string()),
            Cell::plain(&wf.description),
        ]));
    }
    Doc::new().with(Heading::new("Workflows")).with(table)
}

/// Renders a workflow's inputs, gates, and revision metadata for `yunta show`.
#[must_use]
pub fn render_workflow_show(wf: &WorkflowSourceView) -> Doc {
    let mut fields = Fields::new()
        .push_if("workflow", &wf.name)
        .push_if("revision", &wf.revision)
        .push_if(
            "inputs",
            if wf.inputs.is_empty() {
                "none".to_string()
            } else {
                wf.inputs.join(", ")
            },
        );
    for (gate, opts) in &wf.gates {
        fields = fields.push_if(format!("gate {gate}"), opts.join(" | "));
    }
    Doc::new()
        .with(Heading::new(format!("Workflow {}", wf.name)))
        .with(fields)
}

/// Renders static workflow check diagnostics for `yunta check`.
#[must_use]
pub fn render_workflow_check(report: &WorkflowCheckView) -> Doc {
    if report.ok {
        return Doc::new().with(Prose::new("Workflow check passed with zero diagnostics."));
    }
    let mut doc = Doc::new().with(Heading::new("Workflow check failed"));
    for d in &report.diagnostics {
        doc = doc.with(
            Problem::new(Severity::Error, format!("[{}] {}", d.rule, d.message))
                .fix(Fix::said(&d.fix)),
        );
    }
    doc
}

/// Renders configuration check diagnostics for `yunta check --config`.
#[must_use]
pub fn render_config_check(report: &WorkflowCheckView) -> Doc {
    if report.ok {
        return Doc::new().with(Prose::new(
            "Configuration check passed with zero diagnostics.",
        ));
    }
    let mut doc = Doc::new().with(Heading::new("Configuration check failed"));
    for d in &report.diagnostics {
        doc = doc.with(
            Problem::new(Severity::Error, format!("[{}] {}", d.rule, d.message))
                .fix(Fix::said(&d.fix)),
        );
    }
    doc
}

/// Formats [`WorkflowGraphView`] as escaped Mermaid flowchart syntax.
#[must_use]
pub fn format_graph_mermaid(graph: &WorkflowGraphView) -> String {
    let mut id_map = std::collections::BTreeMap::<String, String>::new();
    let mut used = std::collections::BTreeSet::<String>::new();
    for n in &graph.nodes {
        let safe = mermaid_safe_node_id(&n.id, &mut used);
        id_map.insert(n.id.clone(), safe);
    }
    for e in &graph.edges {
        if !id_map.contains_key(&e.from) {
            let safe = mermaid_safe_node_id(&e.from, &mut used);
            id_map.insert(e.from.clone(), safe);
        }
        if !id_map.contains_key(&e.to) {
            let safe = mermaid_safe_node_id(&e.to, &mut used);
            id_map.insert(e.to.clone(), safe);
        }
    }

    let mut out = vec!["flowchart TD".to_string()];
    for n in &graph.nodes {
        let node_id = id_map
            .get(&n.id)
            .map(String::as_str)
            .unwrap_or(n.id.as_str());
        let status = n
            .status
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let label = escape_mermaid_label(&format!("{} [{}]{}", n.id, n.kind, status));
        out.push(format!("  {node_id}[\"{label}\"]"));
    }
    for e in &graph.edges {
        let from_id = id_map
            .get(&e.from)
            .map(String::as_str)
            .unwrap_or(e.from.as_str());
        let to_id = id_map
            .get(&e.to)
            .map(String::as_str)
            .unwrap_or(e.to.as_str());
        if e.label.is_empty() {
            out.push(format!("  {from_id} --> {to_id}"));
        } else {
            let label = escape_mermaid_edge_label(&e.label);
            out.push(format!("  {from_id} -->|\"{label}\"| {to_id}"));
        }
    }
    out.join("\n")
}

/// Formats [`WorkflowGraphView`] as escaped Graphviz DOT syntax using `dot-writer`.
#[must_use]
pub fn format_graph_dot(graph: &WorkflowGraphView) -> String {
    use dot_writer::{Attributes, DotWriter};

    let mut bytes = Vec::new();
    {
        let mut writer = DotWriter::from(&mut bytes);
        let mut digraph = writer.digraph();
        digraph.set_label(&escape_dot_string(&graph.workflow));
        for n in &graph.nodes {
            let label = match &n.status {
                Some(s) => format!(
                    "{}\\n[{}] ({})",
                    escape_dot_string(&n.id),
                    escape_dot_string(&n.kind),
                    escape_dot_string(s)
                ),
                None => format!(
                    "{}\\n[{}]",
                    escape_dot_string(&n.id),
                    escape_dot_string(&n.kind)
                ),
            };
            digraph.node_named(dot_quoted_id(&n.id)).set_label(&label);
        }
        for e in &graph.edges {
            let from_id = dot_quoted_id(&e.from);
            let to_id = dot_quoted_id(&e.to);
            if e.label.is_empty() {
                digraph.edge(from_id, to_id);
            } else {
                digraph
                    .edge(from_id, to_id)
                    .attributes()
                    .set_label(&escape_dot_string(&e.label));
            }
        }
    }
    String::from_utf8(bytes)
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

fn is_mermaid_reserved_id(id: &str) -> bool {
    matches!(
        id.to_ascii_lowercase().as_str(),
        "end"
            | "subgraph"
            | "graph"
            | "flowchart"
            | "classdef"
            | "class"
            | "style"
            | "click"
            | "default"
    )
}

fn mermaid_safe_node_id(raw: &str, used: &mut std::collections::BTreeSet<String>) -> String {
    let valid_bare = !raw.is_empty()
        && !is_mermaid_reserved_id(raw)
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !raw.bytes().next().is_some_and(|b| b.is_ascii_digit());
    let base = if valid_bare {
        raw.to_string()
    } else {
        let mut cleaned = String::from("n_");
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                cleaned.push(ch);
            } else {
                cleaned.push('_');
            }
        }
        cleaned
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn escape_mermaid_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '\r' => {}
            '\n' => out.push_str("<br/>"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_mermaid_edge_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '|' => out.push_str("&#124;"),
            '\r' => {}
            '\n' => out.push_str("<br/>"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_dot_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => {}
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn dot_quoted_id(raw: &str) -> String {
    format!("\"{}\"", escape_dot_string(raw))
}

/// Renders [`WorkflowGraphView`] as a Surco [`Doc`] holding a Mermaid [`Diagram`].
#[must_use]
pub fn render_workflow_graph(graph: &WorkflowGraphView) -> Doc {
    let mermaid = format_graph_mermaid(graph);
    Doc::new()
        .with(Heading::new(format!("Workflow graph: {}", graph.workflow)))
        .with(Diagram::of(&mermaid))
}

/// Renders a preflight report.
#[must_use]
pub fn render_preflight(report: &PreflightReport) -> Doc {
    let mut doc = Doc::new()
        .with(Heading::new(format!("Preflight: {}", report.workflow)))
        .with(
            Fields::new()
                .push_if("status", if report.ok { "ready" } else { "blocked" })
                .push_if("base", &report.base_sha),
        );
    for err in &report.errors {
        doc = doc.with(Problem::new(Severity::Error, err));
    }
    for warn in &report.warnings {
        doc = doc.with(SurcoNote::new(format!("warning: {warn}")));
    }
    doc
}

/// Renders a run receipt for CLI display or PR descriptions.
#[must_use]
pub fn render_receipt(receipt: &Receipt) -> Doc {
    let mut fields = Fields::new()
        .push_if("run", receipt.run.as_str())
        .push_if("through seq", receipt.through.get().to_string())
        .push_if("log digest", receipt.log_digest.as_str())
        .push_if(
            "delivered",
            receipt.delivered_commit.as_deref().unwrap_or("none"),
        )
        .push_if("sessions", receipt.sessions.len().to_string())
        .push_if(
            "tokens",
            format!(
                "{} in / {} out ({} cached, {} weighted)",
                receipt.tokens.uncached_input,
                receipt.tokens.output,
                receipt.tokens.cache_read,
                receipt.tokens.weighted_tokens
            ),
        );
    if !receipt.accepted_without_evidence.is_empty() {
        fields = fields.push_if(
            "accepted without evidence",
            receipt.accepted_without_evidence.len().to_string(),
        );
    }
    for pin in &receipt.knowledge_pins {
        let sha = pin.pinned_sha.as_deref().unwrap_or("local");
        fields = fields.push_if(
            format!("knowledge {}", pin.source_id),
            format!("{} ({}, {} docs)", sha, pin.kind, pin.doc_count),
        );
    }
    Doc::new().with(Heading::new("Run receipt")).with(fields)
}

/// Renders a receipt verification report (`yunta verify`).
#[must_use]
pub fn render_verify(report: &VerifyReport) -> Doc {
    let mut fields = Fields::new()
        .push_if("run", report.run_id.as_str())
        .push_if("verdict", if report.ok { "verified" } else { "invalid" });
    if let Some(digest) = &report.receipt_digest {
        fields = fields.push_if("digest", digest.as_str());
    }
    let mut doc = Doc::new()
        .with(Heading::new("Receipt verification"))
        .with(fields);
    for reason in &report.reasons {
        doc = doc.with(Problem::new(Severity::Error, reason));
    }
    doc
}

/// Renders aggregated token and wall-clock statistics (`yunta stats`).
#[must_use]
pub fn render_stats(stats: &StatsView) -> Doc {
    Doc::new().with(Heading::new("Run statistics")).with(
        Fields::new()
            .push_if("runs", stats.runs.to_string())
            .push_if("sessions", stats.sessions.to_string())
            .push_if("uncached input", stats.tokens.uncached_input.to_string())
            .push_if("cache write", stats.tokens.cache_write.to_string())
            .push_if("cache read", stats.tokens.cache_read.to_string())
            .push_if("output", stats.tokens.output.to_string())
            .push_if("weighted tokens", stats.weighted_tokens.to_string())
            .push_if(
                "cache hit rate",
                format!("{:.1}%", stats.cache_hit_rate * 100.0),
            )
            .push_if("wall clock", format!("{} ms", stats.wall_ms)),
    )
}

/// Renders local daemon health and confinement probe status (`yunta daemon status`).
#[must_use]
pub fn render_daemon_status(status: &DaemonStatusView) -> Doc {
    Doc::new()
        .with(Heading::new("Daemon status"))
        .with(daemon_status_fields(status))
}

pub(crate) fn daemon_status_fields(status: &DaemonStatusView) -> Fields {
    let mut fields = Fields::new()
        .push_if("version", &status.version)
        .push_if("uptime", format!("{}s", status.uptime_secs))
        .push_if("sandbox", &status.sandbox_backend)
        .push_if("live runs", status.live_runs.to_string())
        .push_if("waiting runs", status.waiting_runs.to_string())
        .push_if("active clients", status.active_clients.to_string())
        .push_if("socket", &status.socket_path);
    if let Some(build_id) = &status.build_id {
        fields = fields.push_if("build", build_id);
    }
    if status.failed_deliveries > 0 {
        fields = fields.push_if("failed deliveries", status.failed_deliveries.to_string());
    }
    fields
}

/// Renders installed packs in aligned columns (`yunta pack list`).
#[must_use]
pub fn render_pack_list(packs: &[PackSummary]) -> Doc {
    if packs.is_empty() {
        return Doc::new().with(Prose::new("No packs installed."));
    }
    let mut table = Table::new(vec![
        Column::new("Pack", Holds::Id),
        Column::new("Version", Holds::Words),
        Column::new("Publisher", Holds::Words),
        Column::new("Source", Holds::Rest),
    ]);
    for p in packs {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &p.name),
            Cell::plain(format!("v{}", p.version)),
            Cell::toned(Tone::Muted, &p.publisher),
            Cell::plain(&p.source),
        ]));
    }
    Doc::new().with(Heading::new("Installed packs")).with(table)
}

/// Renders provider CLI availability and host policies in aligned columns (`yunta provider status`).
#[must_use]
pub fn render_provider_list(providers: &[ProviderStatusView]) -> Doc {
    if providers.is_empty() {
        return Doc::new().with(Prose::new("No providers configured."));
    }
    Doc::new()
        .with(Heading::new("Providers"))
        .with(provider_status_table(providers))
}

pub(crate) fn provider_status_table(providers: &[ProviderStatusView]) -> Table {
    let mut table = Table::new(vec![
        Column::new("Provider", Holds::Id),
        Column::new("State", Holds::State),
        Column::new("Binary", Holds::Words),
        Column::new("Hosts", Holds::Prose),
    ]);
    for p in providers {
        let (mark, state, tone) = if p.available {
            (Mark::Done, "available", Tone::Done)
        } else {
            (Mark::Absent, "missing", Tone::Muted)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, &p.id),
                Cell::toned(tone, state),
                Cell::plain(&p.binary),
                Cell::plain(p.hosts.join(", ")),
            ],
        ));
    }
    table
}

/// Renders a structured [`ProtocolError`] with its rule and actionable fix.
#[must_use]
pub fn render_error(err: &ProtocolError) -> Doc {
    let code_text = error_code_label(err.code);
    let title = match &err.rule {
        Some(rule) => format!("{code_text} [{rule}]"),
        None => code_text.to_string(),
    };
    Doc::new().with(Problem::new(Severity::Error, title).fix(Fix::said(&err.fix)))
}

fn status_tone(status: RunStatus) -> Tone {
    match status {
        RunStatus::Finished => Tone::Done,
        RunStatus::Running => Tone::Running,
        RunStatus::Waiting => Tone::NeedsYou,
        RunStatus::Stopped => Tone::Caution,
        RunStatus::Closed => Tone::Failed,
    }
}

pub(crate) fn run_status_label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "running",
        RunStatus::Waiting => "waiting",
        RunStatus::Stopped => "stopped",
        RunStatus::Finished => "finished",
        RunStatus::Closed => "closed",
    }
}

pub(crate) fn decision_kind_label(kind: DecisionKind) -> &'static str {
    match kind {
        DecisionKind::Gate => "gate",
        DecisionKind::Questions => "questions",
        DecisionKind::Scope => "scope",
        DecisionKind::Contest => "contest",
        DecisionKind::JudgeChange => "judge change",
        DecisionKind::Failure => "failure",
        DecisionKind::Cap => "cap",
        DecisionKind::Reopen => "reopen",
    }
}

fn stop_reason_label(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::Person => "person",
        StopReason::Cap { .. } => "cap",
        StopReason::ProviderLimit { .. } => "provider limit",
        StopReason::QuotaExhausted => "quota exhausted",
        StopReason::Authentication => "authentication",
        StopReason::EngineFault { .. } => "engine fault",
    }
}

fn run_outcome_label(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Delivered => "delivered",
        RunOutcome::NoChanges => "no changes",
    }
}

fn error_code_label(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::Invalid => "invalid",
        ErrorCode::NotFound => "not found",
        ErrorCode::Conflict => "conflict",
        ErrorCode::Refused => "refused",
        ErrorCode::Unauthenticated => "unauthenticated",
        ErrorCode::Forbidden => "forbidden",
        ErrorCode::Unavailable => "unavailable",
        ErrorCode::Incompatible => "incompatible",
        ErrorCode::Internal => "internal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_protocol::views::{GraphEdgeView, GraphNodeView};

    #[test]
    fn format_graph_dot_and_mermaid_escape_special_chars_and_reserved_ids() {
        let graph = WorkflowGraphView {
            workflow: "deploy \"prod\"\nmain".into(),
            nodes: vec![
                GraphNodeView {
                    id: "plan-1".into(),
                    kind: "session".into(),
                    status: Some("waiting".into()),
                    standby: false,
                },
                GraphNodeView {
                    id: "end".into(),
                    kind: "gate".into(),
                    status: None,
                    standby: false,
                },
                GraphNodeView {
                    id: "node \"q\"".into(),
                    kind: "command".into(),
                    status: Some("a\nb".into()),
                    standby: false,
                },
            ],
            edges: vec![
                GraphEdgeView {
                    from: "plan-1".into(),
                    to: "end".into(),
                    label: "approve | \"go\"".into(),
                    kind: "route".into(),
                },
                GraphEdgeView {
                    from: "end".into(),
                    to: "node \"q\"".into(),
                    label: String::new(),
                    kind: "sequence".into(),
                },
            ],
        };

        let dot = format_graph_dot(&graph);
        assert!(dot.starts_with("digraph"), "expected digraph:\n{dot}");
        assert!(
            dot.contains("label=\"deploy \\\"prod\\\"\\nmain\""),
            "escaped graph label:\n{dot}"
        );
        assert!(
            dot.contains("\"node \\\"q\\\"\""),
            "escaped DOT node ID:\n{dot}"
        );
        assert!(
            dot.contains("label=\"approve | \\\"go\\\"\""),
            "escaped DOT edge label:\n{dot}"
        );

        let mermaid = format_graph_mermaid(&graph);
        assert!(mermaid.starts_with("flowchart TD"));
        assert!(
            mermaid.contains("n_end[\"end [gate]\"]"),
            "reserved `end` ID must be prefixed:\n{mermaid}"
        );
        assert!(
            mermaid.contains("&quot;"),
            "Mermaid quotes must be escaped:\n{mermaid}"
        );
        assert!(
            mermaid.contains("&#124;"),
            "Mermaid edge pipe must be escaped:\n{mermaid}"
        );
        assert!(
            mermaid.contains("<br/>"),
            "Mermaid newlines must be escaped:\n{mermaid}"
        );
    }
}
