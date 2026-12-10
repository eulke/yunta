//! Platform method renderers: workspace naming, federated knowledge, work-item
//! ingestion, adoption, metrics, learning, merge queue, initiatives, and deployments.

use surco_core::components::{
    Cell, Code, Column, Fields, Fix, Heading, Headline, Holds, Problem, Prose, Row, Section,
    Severity, Table,
};
use surco_core::{Doc, Line, Mark, Tone};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::learning::LearningProposal;
use yunta_domain::merge_queue::MergeQueueItem;
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::naming::ResolvedWorkspaceNames;
use yunta_protocol::methods::{
    AdoptionStatusView, DeploymentStatusResult, IngestionSubmitResult, InitiativeAbortResult,
    InitiativeCheckResult, InitiativeListResult, KnowledgeGetResult, KnowledgeResolveResult,
    KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncResult, LearningProposalsResult,
    LearningSignalsResult, LearningTriggerResult, MergeQueueStatusView, MergeQueueVerifyResult,
    MetricsExportResult, MetricsFlakyResult,
};

use super::labels::{
    adoption_level_label, deployment_outcome_label, initiative_stage_label, initiative_state_label,
    knowledge_kind_label, knowledge_mode_label, learning_proposal_status_label,
    learning_signal_label, merge_queue_mode_label,
};
use super::truncate_preview;

/// Maximum characters shown per snippet cell in search tables.
const SNIPPET_PREVIEW_LIMIT: usize = 96;

/// Basis points divisor (`100.00% = 10_000 bps`) used when formatting percentages.
const BASIS_POINTS_DIVISOR: f64 = 100.0;

/// Cents per US dollar used when formatting estimated token costs.
const CENTS_PER_DOLLAR: f64 = 100.0;

/// Renders workspace naming preview (`yunta workspace preview`).
#[must_use]
pub fn render_workspace_preview(names: &ResolvedWorkspaceNames) -> Doc {
    let mut fields = Fields::new()
        .push_literal("branch", &names.branch_name)
        .push_literal("worktree", &names.worktree_rel_path)
        .push_if(
            "used fallback",
            if names.used_fallback { "yes" } else { "no" },
        )
        .push_if(
            "used tiebreaker",
            if names.used_tiebreaker { "yes" } else { "no" },
        );
    for (k, v) in &names.resolved_vars {
        fields = fields.push_if(format!("var {k}"), v);
    }
    Doc::new()
        .with(Heading::new("Workspace preview"))
        .with(fields)
}

/// Renders federated knowledge sources (`yunta knowledge sources`).
#[must_use]
pub fn render_knowledge_sources(res: &KnowledgeSourcesResult) -> Doc {
    if res.sources.is_empty() {
        return Doc::new().with(Prose::new("No knowledge sources configured."));
    }
    let mut table = Table::new(vec![
        Column::new("Source", Holds::Id),
        Column::new("Kind", Holds::Words),
        Column::new("Mode", Holds::Words),
        Column::new("Precedence", Holds::Figure),
        Column::new("Location", Holds::Rest),
    ]);
    for s in &res.sources {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &s.source_id),
            Cell::plain(knowledge_kind_label(s.kind)),
            Cell::plain(knowledge_mode_label(s.mode)),
            Cell::plain(s.precedence.to_string()),
            Cell::plain(&s.location),
        ]));
    }
    Doc::new()
        .with(Heading::new("Knowledge sources"))
        .with(table)
}

/// Renders compiled knowledge resolution (`yunta knowledge resolve`).
#[must_use]
pub fn render_knowledge_resolve(res: &KnowledgeResolveResult) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Resolved knowledge")).with(
        Fields::new()
            .push_if("pins", res.pins.len().to_string())
            .push_if("bytes", res.compiled.markdown.len().to_string())
            .push_if("documents", res.compiled.injected_docs.len().to_string()),
    );
    if !res.pins.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Source", Holds::Id),
            Column::new("Kind", Holds::Words),
            Column::new("Docs", Holds::Figure),
            Column::new("Pin", Holds::Rest),
        ]);
        for pin in &res.pins {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, &pin.source_id),
                Cell::plain(&pin.kind),
                Cell::plain(pin.doc_count.to_string()),
                Cell::plain(pin.pinned_sha.as_deref().unwrap_or("local")),
            ]));
        }
        doc = doc.with(table);
    }
    doc
}

/// Renders federated knowledge search hits (`yunta knowledge search`).
#[must_use]
pub fn render_knowledge_search(res: &KnowledgeSearchResult) -> Doc {
    if res.hits.is_empty() {
        return Doc::new().with(Prose::new("No matching knowledge documents found."));
    }
    let mut table = Table::new(vec![
        Column::new("Source", Holds::Words),
        Column::new("Path", Holds::Id),
        Column::new("Score", Holds::Figure),
        Column::new("Snippet", Holds::Prose),
    ]);
    for h in &res.hits {
        table = table.row(Row::new(vec![
            Cell::plain(&h.source_id),
            Cell::toned(Tone::Strong, &h.path),
            Cell::plain(h.score.to_string()),
            Cell::plain(truncate_preview(&h.snippet, SNIPPET_PREVIEW_LIMIT)),
        ]));
    }
    Doc::new().with(Heading::new("Knowledge hits")).with(table)
}

/// Renders one knowledge document slice (`yunta knowledge get`).
#[must_use]
pub fn render_knowledge_get(res: &KnowledgeGetResult) -> Doc {
    let mut fields = Fields::new()
        .push_literal("source", &res.source_id)
        .push_literal("path", &res.path)
        .push_if(
            "lines",
            format!("{}-{} of {}", res.start_line, res.end_line, res.total_lines),
        );
    if let Some(sha) = &res.pinned_sha {
        fields = fields.push_literal("pinned sha", sha);
    }
    Doc::new()
        .with(Heading::new(format!("{}:{}", res.source_id, res.path)))
        .with(fields)
        .with(Code::whole(&res.path, None, &res.content))
}

/// Renders knowledge mirror synchronization pins (`yunta knowledge sync`).
#[must_use]
pub fn render_knowledge_sync(res: &KnowledgeSyncResult) -> Doc {
    if res.synced.is_empty() {
        return Doc::new().with(Prose::new("No knowledge sources synchronized."));
    }
    let mut table = Table::new(vec![
        Column::new("Source", Holds::Id),
        Column::new("Kind", Holds::Words),
        Column::new("Docs", Holds::Figure),
        Column::new("Pin", Holds::Rest),
    ]);
    for pin in &res.synced {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &pin.source_id),
            Cell::plain(&pin.kind),
            Cell::plain(pin.doc_count.to_string()),
            Cell::plain(pin.pinned_sha.as_deref().unwrap_or("local")),
        ]));
    }
    Doc::new()
        .with(Heading::new("Synchronized knowledge"))
        .with(table)
}

/// Renders work-item ingestion outcome (`yunta ingest submit`).
#[must_use]
pub fn render_ingestion_submit(res: &IngestionSubmitResult) -> Doc {
    let mut fields = Fields::new()
        .push_if("accepted", if res.accepted { "yes" } else { "no" })
        .push_if("deduplicated", if res.deduplicated { "yes" } else { "no" })
        .push_if("occurrences", res.occurrence_count.to_string())
        .push_if(
            "untrusted gated",
            if res.gated_untrusted { "yes" } else { "no" },
        )
        .push_if("adoption level", adoption_level_label(res.effective_level));
    if let Some(run_id) = &res.run_id {
        fields = fields.push_literal("run", run_id.as_str());
    }
    Doc::new()
        .with(Headline::new(
            if res.accepted {
                Mark::Done
            } else {
                Mark::Absent
            },
            "Work item ingested",
            if res.deduplicated {
                "deduplicated"
            } else if res.accepted {
                "accepted"
            } else {
                "ignored"
            },
        ))
        .with(fields)
}

/// Renders gradual adoption status (`yunta adoption status|promote`).
#[must_use]
pub fn render_adoption_status(view: &AdoptionStatusView) -> Doc {
    Doc::new().with(Heading::new("Adoption status")).with(
        Fields::new()
            .push_literal("project", &view.project_id)
            .push_literal("pack", &view.pack_ref)
            .push_if("current", adoption_level_label(view.current_level))
            .push_if(
                "policy ceiling",
                adoption_level_label(view.policy_max_level),
            )
            .push_if("effective", adoption_level_label(view.effective_level)),
    )
}

/// Renders the four-quadrant metrics summary (`yunta metrics summary`).
#[must_use]
pub fn render_metrics_summary(view: &MetricsSummaryView) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Factory health metrics"));
    if let Some(f) = &view.flow {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Flow")).with(
                Fields::new()
                    .push_if("total runs", f.total_runs.to_string())
                    .push_if("running", f.running_runs.to_string())
                    .push_if("waiting", f.waiting_runs.to_string())
                    .push_if("finished", f.finished_runs.to_string())
                    .push_if("delivered", f.delivered_runs.to_string())
                    .push_if("median duration", format!("{} ms", f.median_duration_ms)),
            ),
        );
    }
    if let Some(q) = &view.quality_rework {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Quality and rework")).with(
                Fields::new()
                    .push_if("reroutes", q.total_reroutes.to_string())
                    .push_if("open findings", q.open_findings.to_string())
                    .push_if("quarantined flaky", q.quarantined_flaky_tests.to_string())
                    .push_if(
                        "clean delivery rate",
                        format!(
                            "{:.1}%",
                            f64::from(q.clean_delivery_rate_bps) / BASIS_POINTS_DIVISOR
                        ),
                    ),
            ),
        );
    }
    if let Some(h) = &view.harness_health {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Harness health")).with(
                Fields::new()
                    .push_if("confined runs", h.confined_runs.to_string())
                    .push_if("untrusted gated", h.untrusted_gated_runs.to_string())
                    .push_if("policy refusals", h.policy_refusals.to_string())
                    .push_if("engine faults", h.engine_faults.to_string()),
            ),
        );
    }
    if let Some(e) = &view.economics {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Economics")).with(
                Fields::new()
                    .push_if("weighted tokens", e.total_weighted_tokens.to_string())
                    .push_if("cache read tokens", e.total_cache_read_tokens.to_string())
                    .push_if(
                        "avg tokens per run",
                        e.avg_weighted_tokens_per_run.to_string(),
                    )
                    .push_if(
                        "estimated cost",
                        format!("${:.2}", e.estimated_cost_cents as f64 / CENTS_PER_DOLLAR),
                    ),
            ),
        );
    }
    if view.flow.is_none()
        && view.quality_rework.is_none()
        && view.harness_health.is_none()
        && view.economics.is_none()
    {
        doc = doc.with(Prose::new("All metric quadrants are hidden by policy."));
    }
    doc
}

/// Renders flaky test observations (`yunta metrics flaky`).
#[must_use]
pub fn render_metrics_flaky(res: &MetricsFlakyResult) -> Doc {
    if res.tests.is_empty() {
        return Doc::new().with(Prose::new("No flaky tests recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Test", Holds::Id),
        Column::new("Project", Holds::Words),
        Column::new("Failures", Holds::Figure),
        Column::new("Runs", Holds::Figure),
        Column::new("Rate", Holds::Figure),
        Column::new("State", Holds::State),
    ]);
    for t in &res.tests {
        let (mark, state, tone) = if t.quarantined {
            (Mark::NeedsYou, "quarantined", Tone::Caution)
        } else {
            (Mark::Absent, "observed", Tone::Muted)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, &t.test_id),
                Cell::plain(&t.project_id),
                Cell::plain(t.failures.to_string()),
                Cell::plain(t.total_runs.to_string()),
                Cell::plain(format!(
                    "{:.1}%",
                    f64::from(t.failure_rate_bps) / BASIS_POINTS_DIVISOR
                )),
                Cell::toned(tone, state),
            ],
        ));
    }
    Doc::new().with(Heading::new("Flaky tests")).with(table)
}

/// Renders Prometheus export plus summary (`yunta metrics export`).
#[must_use]
pub fn render_metrics_export(res: &MetricsExportResult) -> Doc {
    let mut doc = render_metrics_summary(&res.summary);
    if !res.prometheus.trim().is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "OpenMetrics exposition"))
                .with(Code::whole("metrics.prom", None, res.prometheus.trim_end())),
        );
    }
    doc
}

/// Renders continuous learning signals and clusters (`yunta learning signals`).
#[must_use]
pub fn render_learning_signals(res: &LearningSignalsResult) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Learning signals")).with(
        Fields::new()
            .push_if("signals", res.signals.len().to_string())
            .push_if("clusters", res.clusters.len().to_string()),
    );
    if !res.signals.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Seq", Holds::Figure),
            Column::new("Kind", Holds::Words),
            Column::new("Area", Holds::Words),
            Column::new("Run", Holds::Id),
        ]);
        for s in &res.signals {
            table = table.row(Row::new(vec![
                Cell::plain(s.signal_seq.to_string()),
                Cell::toned(Tone::Strong, learning_signal_label(s.kind)),
                Cell::plain(&s.area),
                Cell::plain(&s.run_id),
            ]));
        }
        doc = doc.with(table);
    }
    doc
}

/// Renders learning Draft PR proposals (`yunta learning proposals`).
#[must_use]
pub fn render_learning_proposals(res: &LearningProposalsResult) -> Doc {
    if res.proposals.is_empty() {
        return Doc::new().with(Prose::new("No learning proposals recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Proposal", Holds::Id),
        Column::new("Status", Holds::State),
        Column::new("Target", Holds::Words),
        Column::new("Title", Holds::Prose),
    ]);
    for p in &res.proposals {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &p.proposal_id),
            Cell::plain(learning_proposal_status_label(p.status)),
            Cell::plain(format!("{}:{}", p.target_source_id, p.target_path)),
            Cell::plain(&p.title),
        ]));
    }
    Doc::new()
        .with(Heading::new("Learning proposals"))
        .with(table)
}

/// Renders a single learning proposal (`yunta learning dismiss`).
#[must_use]
pub fn render_learning_proposal(p: &LearningProposal) -> Doc {
    let mut fields = Fields::new()
        .push_literal("proposal", &p.proposal_id)
        .push_if("status", learning_proposal_status_label(p.status))
        .push_literal(
            "target",
            format!("{}:{}", p.target_source_id, p.target_path),
        )
        .push_if("title", &p.title)
        .push_if("summary", &p.summary);
    if let Some(url) = &p.pr_url {
        fields = fields.push_literal("pull request", url);
    }
    Doc::new()
        .with(Heading::new("Learning proposal"))
        .with(fields)
}

/// Renders a manual learning cycle trigger (`yunta learning trigger`).
#[must_use]
pub fn render_learning_trigger(res: &LearningTriggerResult) -> Doc {
    Doc::new().with(Heading::new("Learning cycle")).with(
        Fields::new()
            .push_if("clusters considered", res.clusters_considered.to_string())
            .push_if("proposals opened", res.proposals_opened.len().to_string())
            .push_if("skipped cooldown", res.skipped_cooldown.to_string()),
    )
}

/// Renders the PR-only merge queue (`yunta merge-queue status`).
#[must_use]
pub fn render_merge_queue_status(view: &MergeQueueStatusView) -> Doc {
    let doc = Doc::new().with(Heading::new("Merge queue")).with(
        Fields::new()
            .push_if("mode", merge_queue_mode_label(view.mode))
            .push_if("paused", if view.paused { "yes" } else { "no" })
            .push_if("items", view.items.len().to_string()),
    );
    if view.items.is_empty() {
        return doc.with(Prose::new("Merge queue is empty."));
    }
    let mut table = Table::new(vec![
        Column::new("Item", Holds::Id),
        Column::new("PR", Holds::Figure),
        Column::new("State", Holds::State),
        Column::new("Branch", Holds::Rest),
    ]);
    for item in &view.items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &item.item_id),
            Cell::plain(format!("#{}", item.pr_number)),
            Cell::plain(item.state.as_str()),
            Cell::plain(format!("{} -> {}", item.branch_name, item.target_branch)),
        ]));
    }
    doc.with(table)
}

/// Renders one merge queue item (`enqueue`, `pause`, `resume`, `evict`).
#[must_use]
pub fn render_merge_queue_item(item: &MergeQueueItem) -> Doc {
    let mut fields = Fields::new()
        .push_literal("item", &item.item_id)
        .push_literal("project", &item.project_id)
        .push_if("pull request", format!("#{}", item.pr_number))
        .push_literal("run", &item.run_id)
        .push_literal("branch", &item.branch_name)
        .push_literal("target", &item.target_branch)
        .push_if("state", item.state.as_str())
        .push_if("repairs", item.repair_count.to_string());
    if let Some(sha) = &item.merge_sha {
        fields = fields.push_literal("merge sha", sha);
    }
    Doc::new()
        .with(Heading::new("Merge queue item"))
        .with(fields)
}

/// Renders merge queue rejudgment receipt verification (`yunta verify --queue-item`).
#[must_use]
pub fn render_merge_queue_verify(res: &MergeQueueVerifyResult) -> Doc {
    let mut fields = Fields::new()
        .push_literal("item", &res.item.item_id)
        .push_if("verdict", if res.ok { "verified" } else { "invalid" })
        .push_if("state", res.item.state.as_str())
        .push_if("events", res.events.len().to_string());
    if let Some(receipt) = &res.rejudgment_receipt {
        fields = fields
            .push_literal("parent receipt", receipt.parent_receipt.as_str())
            .push_literal("head sha", &receipt.head_sha);
    }
    let mut doc = Doc::new()
        .with(Heading::new("Merge queue verification"))
        .with(fields);
    for p in &res.problems {
        doc = doc.with(Problem::new(Severity::Error, p));
    }
    doc
}

/// Renders one multi-repository initiative (`yunta initiative get|start|pause|resume|define`).
#[must_use]
pub fn render_initiative(view: &InitiativeView) -> Doc {
    let mut doc = Doc::new()
        .with(Heading::new(format!("Initiative {}", view.id)))
        .with(
            Fields::new()
                .push_if("state", initiative_state_label(view.state))
                .push_if("description", &view.description),
        );
    if !view.stages.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Stage", Holds::Id),
            Column::new("Project", Holds::Words),
            Column::new("Workflow", Holds::Words),
            Column::new("Status", Holds::State),
        ]);
        for s in &view.stages {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, &s.id),
                Cell::plain(&s.project_id),
                Cell::plain(&s.workflow),
                Cell::plain(initiative_stage_label(s.status)),
            ]));
        }
        doc = doc.with(table);
    }
    doc
}

/// Renders static initiative DAG check (`yunta initiative check`).
#[must_use]
pub fn render_initiative_check(res: &InitiativeCheckResult) -> Doc {
    if res.ok {
        return Doc::new().with(Prose::new("Initiative check passed with zero errors."));
    }
    let mut doc = Doc::new().with(Heading::new("Initiative check failed"));
    for e in &res.errors {
        doc = doc.with(Problem::new(Severity::Error, e).fix(Fix::said("update initiative spec")));
    }
    doc
}

/// Renders all defined initiatives (`yunta initiative list`).
#[must_use]
pub fn render_initiative_list(res: &InitiativeListResult) -> Doc {
    if res.initiatives.is_empty() {
        return Doc::new().with(Prose::new("No initiatives defined."));
    }
    let mut table = Table::new(vec![
        Column::new("Initiative", Holds::Id),
        Column::new("State", Holds::State),
        Column::new("Stages", Holds::Figure),
        Column::new("Description", Holds::Prose),
    ]);
    for i in &res.initiatives {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &i.id),
            Cell::plain(initiative_state_label(i.state)),
            Cell::plain(i.stages.len().to_string()),
            Cell::plain(&i.description),
        ]));
    }
    Doc::new().with(Heading::new("Initiatives")).with(table)
}

/// Renders initiative abort with any required compensation reverts (`yunta initiative abort`).
#[must_use]
pub fn render_initiative_abort(res: &InitiativeAbortResult) -> Doc {
    let mut doc = render_initiative(&res.initiative);
    if !res.compensation_reverts.is_empty() {
        let mut fields = Fields::new();
        for (stage, sha) in &res.compensation_reverts {
            fields = fields.push_literal(stage, sha);
        }
        doc = doc.with(
            Section::new(Line::new().push(Tone::Caution, "Compensation reverts required"))
                .with(fields),
        );
    }
    doc
}

/// Renders deployment status correlation (`yunta deployment status`).
#[must_use]
pub fn render_deployment_status(res: &DeploymentStatusResult) -> Doc {
    Doc::new().with(Heading::new("Deployment status")).with(
        Fields::new()
            .push_literal("project", &res.record.project_id)
            .push_if("environment", &res.record.environment)
            .push_literal("merge sha", &res.record.merge_sha)
            .push_if("outcome", deployment_outcome_label(res.record.outcome))
            .push_if("demoted packs", res.demoted_packs.to_string()),
    )
}
