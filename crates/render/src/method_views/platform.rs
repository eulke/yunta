//! Platform method renderers: workspace naming, federated knowledge, work-item
//! ingestion, adoption, metrics, learning, merge queue, initiatives, and deployments.

use surco_core::{Document, IconKind, TableRow};
use surco_tokens::Tone;
use yunta_domain::breakdown::Breakdown;
use yunta_domain::initiative::InitiativeView;
use yunta_domain::learning::LearningProposal;
use yunta_domain::mark::{Answerer, Marked};
use yunta_domain::merge_queue::MergeQueueItem;
use yunta_domain::metrics::{EconomicsMetrics, MetricsSummaryView};
use yunta_domain::naming::ResolvedWorkspaceNames;
use yunta_domain::spend::{tokens_reading, Used};
use yunta_protocol::methods::{
    AdoptionStatusView, DeploymentStatusResult, IngestionSubmitResult, InitiativeAbortResult,
    InitiativeCheckResult, InitiativeListResult, KnowledgeGetResult, KnowledgeResolveResult,
    KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncResult, LearningProposalsResult,
    LearningSignalsResult, LearningTriggerResult, MergeQueueStatusView, MergeQueueVerifyResult,
    MetricsExportResult, MetricsFlakyResult,
};

use super::labels::{
    adoption_level_label, knowledge_kind_label, knowledge_mode_label, learning_signal_label,
    merge_queue_mode_label,
};
use super::truncate_preview;
use super::usage::cost_in_words;
use crate::blocks::{
    cell_plain, cell_strong, cell_toned, code_block, col_left, col_right, headline_doc, kv,
    kv_block, kv_code, problem_callout, prose, section, section_toned, table_block, titled_doc,
};
use crate::mark::tone_of;

/// Maximum characters shown per snippet cell in search tables.
const SNIPPET_PREVIEW_LIMIT: usize = 96;

/// Basis points divisor (`100.00% = 10_000 bps`) used when formatting percentages.
const BASIS_POINTS_DIVISOR: f64 = 100.0;

/// Renders workspace naming preview (`yunta workspace preview`).
#[must_use]
pub fn render_workspace_preview(names: &ResolvedWorkspaceNames) -> Document {
    let mut rows = vec![
        kv_code("branch", &names.branch_name),
        kv_code("worktree", &names.worktree_rel_path),
        kv(
            "used fallback",
            if names.used_fallback { "yes" } else { "no" },
        ),
        kv(
            "used tiebreaker",
            if names.used_tiebreaker { "yes" } else { "no" },
        ),
    ];
    for (k, v) in &names.resolved_vars {
        rows.push(kv(format!("var {k}"), v));
    }
    titled_doc("Workspace preview").with(kv_block(rows))
}

/// Renders federated knowledge sources (`yunta knowledge sources`).
#[must_use]
pub fn render_knowledge_sources(res: &KnowledgeSourcesResult) -> Document {
    if res.sources.is_empty() {
        return titled_doc("Knowledge sources").with(prose("No knowledge sources configured."));
    }
    let rows = res
        .sources
        .iter()
        .map(|s| {
            TableRow::new(vec![
                cell_strong(&s.source_id),
                cell_plain(knowledge_kind_label(s.kind)),
                cell_plain(knowledge_mode_label(s.mode)),
                cell_plain(s.precedence.to_string()),
                cell_plain(&s.location),
            ])
        })
        .collect();
    titled_doc("Knowledge sources").with(table_block(
        vec![
            col_left("Source"),
            col_left("Kind"),
            col_left("Mode"),
            col_right("Precedence"),
            col_left("Location"),
        ],
        rows,
    ))
}

/// Renders compiled knowledge resolution (`yunta knowledge resolve`).
#[must_use]
pub fn render_knowledge_resolve(res: &KnowledgeResolveResult) -> Document {
    let mut doc = titled_doc("Resolved knowledge").with(kv_block(vec![
        kv("pins", res.pins.len().to_string()),
        kv("bytes", res.compiled.markdown.len().to_string()),
        kv("documents", res.compiled.injected_docs.len().to_string()),
    ]));
    if !res.pins.is_empty() {
        let rows = res
            .pins
            .iter()
            .map(|pin| {
                TableRow::new(vec![
                    cell_strong(&pin.source_id),
                    cell_plain(&pin.kind),
                    cell_plain(pin.doc_count.to_string()),
                    cell_plain(pin.pinned_sha.as_deref().unwrap_or("local")),
                ])
            })
            .collect();
        doc = doc.with(table_block(
            vec![
                col_left("Source"),
                col_left("Kind"),
                col_right("Docs"),
                col_left("Pin"),
            ],
            rows,
        ));
    }
    doc
}

/// Renders federated knowledge search hits (`yunta knowledge search`).
#[must_use]
pub fn render_knowledge_search(res: &KnowledgeSearchResult) -> Document {
    if res.hits.is_empty() {
        return titled_doc("Knowledge hits").with(prose("No matching knowledge documents found."));
    }
    let rows = res
        .hits
        .iter()
        .map(|h| {
            TableRow::new(vec![
                cell_plain(&h.source_id),
                cell_strong(&h.path),
                cell_plain(h.score.to_string()),
                cell_plain(truncate_preview(&h.snippet, SNIPPET_PREVIEW_LIMIT)),
            ])
        })
        .collect();
    titled_doc("Knowledge hits").with(table_block(
        vec![
            col_left("Source"),
            col_left("Path"),
            col_right("Score"),
            col_left("Snippet"),
        ],
        rows,
    ))
}

/// Renders one knowledge document slice (`yunta knowledge get`).
#[must_use]
pub fn render_knowledge_get(res: &KnowledgeGetResult) -> Document {
    let mut rows = vec![
        kv_code("source", &res.source_id),
        kv_code("path", &res.path),
        kv(
            "lines",
            format!("{}-{} of {}", res.start_line, res.end_line, res.total_lines),
        ),
    ];
    if let Some(sha) = &res.pinned_sha {
        rows.push(kv_code("pinned sha", sha));
    }
    titled_doc(format!("{}:{}", res.source_id, res.path))
        .with(kv_block(rows))
        .with(code_block(&res.path, None, &res.content))
}

/// Renders knowledge mirror synchronization pins (`yunta knowledge sync`).
#[must_use]
pub fn render_knowledge_sync(res: &KnowledgeSyncResult) -> Document {
    if res.synced.is_empty() {
        return titled_doc("Synchronized knowledge")
            .with(prose("No knowledge sources synchronized."));
    }
    let rows = res
        .synced
        .iter()
        .map(|pin| {
            TableRow::new(vec![
                cell_strong(&pin.source_id),
                cell_plain(&pin.kind),
                cell_plain(pin.doc_count.to_string()),
                cell_plain(pin.pinned_sha.as_deref().unwrap_or("local")),
            ])
        })
        .collect();
    titled_doc("Synchronized knowledge").with(table_block(
        vec![
            col_left("Source"),
            col_left("Kind"),
            col_right("Docs"),
            col_left("Pin"),
        ],
        rows,
    ))
}

/// A project with the workspace the work is for, when there is one.
pub(super) fn place(project: &str, workspace: Option<&str>) -> String {
    match workspace {
        Some(workspace) => format!("{project} ({workspace})"),
        None => project.to_owned(),
    }
}

/// Renders where the work of an event went (`yunta ingest submit`): one row per run it started or
/// joined, then one per destination left without a run, with the reason.
#[must_use]
pub fn render_ingestion_submit(res: &IngestionSubmitResult) -> Document {
    let started = res.runs.iter().filter(|run| run.started).count();
    let counts = [
        (started, "started"),
        (res.runs.len() - started, "joined"),
        (res.refused.len(), "refused"),
    ];
    let status = counts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, outcome)| format!("{count} {outcome}"))
        .collect::<Vec<_>>()
        .join(", ");
    let (tone, icon) = if !res.refused.is_empty() {
        (Tone::Warning, None)
    } else if started > 0 {
        (Tone::Success, Some(IconKind::Check))
    } else {
        (Tone::Muted, None)
    };
    let status = if status.is_empty() {
        "nothing new to do"
    } else {
        status.as_str()
    };
    let mut doc = headline_doc(tone, icon, "Work item ingested", status);
    if !res.runs.is_empty() {
        let rows = res
            .runs
            .iter()
            .map(|run| {
                TableRow::new(vec![
                    cell_strong(run.run_id.as_str()),
                    cell_plain(place(&run.project, run.workspace.as_deref())),
                    cell_plain(&run.workflow),
                    cell_plain(match (run.started, run.gated_untrusted) {
                        (true, true) => "started, waits for approval",
                        (true, false) => "started",
                        (false, _) => "joined",
                    }),
                    cell_plain(run.occurrence_count.to_string()),
                    cell_plain(adoption_level_label(run.effective_level)),
                ])
            })
            .collect();
        doc = doc.with(table_block(
            vec![
                col_left("Run"),
                col_left("Project"),
                col_left("Workflow"),
                col_left("Outcome"),
                col_right("Events"),
                col_left("Adoption level"),
            ],
            rows,
        ));
    }
    if !res.refused.is_empty() {
        let rows = res
            .refused
            .iter()
            .map(|refused| {
                TableRow::new(vec![
                    cell_plain(place(&refused.project, refused.workspace.as_deref())),
                    cell_plain(&refused.workflow),
                    cell_toned(
                        Tone::Warning,
                        refused.error.rule.as_deref().unwrap_or("refused"),
                    ),
                    cell_plain(&refused.error.problem),
                ])
            })
            .collect();
        doc = doc.with(table_block(
            vec![
                col_left("Project"),
                col_left("Workflow"),
                col_left("Rule"),
                col_left("Reason"),
            ],
            rows,
        ));
    }
    doc
}

/// Renders gradual adoption status (`yunta adoption status|promote`).
#[must_use]
pub fn render_adoption_status(view: &AdoptionStatusView) -> Document {
    titled_doc("Adoption status").with(kv_block(vec![
        kv_code("project", &view.project_id),
        kv_code("pack", &view.pack_ref),
        kv("current", adoption_level_label(view.current_level)),
        kv(
            "policy ceiling",
            adoption_level_label(view.policy_max_level),
        ),
        kv("effective", adoption_level_label(view.effective_level)),
    ]))
}

/// Renders the four-quadrant metrics summary (`yunta metrics summary`).
#[must_use]
pub fn render_metrics_summary(view: &MetricsSummaryView) -> Document {
    let mut doc = titled_doc("Factory health metrics");
    if let Some(f) = &view.flow {
        doc = doc.with(section(
            "Flow",
            vec![kv_block(vec![
                kv("total runs", f.total_runs.to_string()),
                kv("running", f.running_runs.to_string()),
                kv("waiting for an answer", f.waiting_runs.to_string()),
                kv("finished", f.finished_runs.to_string()),
                kv("delivered", f.delivered_runs.to_string()),
                kv("median duration", format!("{} ms", f.median_duration_ms)),
            ])],
        ));
    }
    if let Some(q) = &view.quality_rework {
        doc = doc.with(section(
            "Quality and rework",
            vec![kv_block(vec![
                kv("repeat visits", q.repeat_visits.said()),
                kv("open findings", q.open_findings.to_string()),
                kv("quarantined flaky", q.quarantined_flaky_tests.to_string()),
                kv(
                    "clean delivery rate",
                    format!(
                        "{:.1}%",
                        f64::from(q.clean_delivery_rate_bps) / BASIS_POINTS_DIVISOR
                    ),
                ),
            ])],
        ));
    }
    if let Some(h) = &view.harness_health {
        doc = doc.with(section(
            "Harness health",
            vec![kv_block(vec![
                kv("confined runs", h.confined_runs.to_string()),
                kv("untrusted gated", h.untrusted_gated_runs.to_string()),
                kv("policy refusals", h.policy_refusals.to_string()),
                kv("engine faults", h.engine_faults.to_string()),
            ])],
        ));
    }
    if let Some(e) = &view.economics {
        doc = doc.with(section(
            "Economics",
            vec![kv_block(vec![
                kv("cost", what_runs_cost(e)),
                kv("tokens", tokens_reading(e.tokens)),
                kv("read from the cache", cache_share(e)),
                kv("average cost of a run", e.avg_cost_per_run.reading()),
            ])],
        ));
    }
    if view.flow.is_none()
        && view.quality_rework.is_none()
        && view.harness_health.is_none()
        && view.economics.is_none()
    {
        doc = doc.with(prose("All metric quadrants are hidden by policy."));
    }
    doc
}

fn what_runs_cost(economics: &EconomicsMetrics) -> String {
    cost_in_words(Used {
        cost: economics.cost,
        tokens: economics.tokens,
        unpriced_tokens: economics.unpriced_tokens,
    })
}

/// The part of what the models were sent that they read again: `97.6%`.
fn cache_share(economics: &EconomicsMetrics) -> String {
    let sent = economics.input_tokens.max(1) as f64;
    format!("{:.1}%", economics.cache_read_tokens as f64 / sent * 100.0)
}

/// Renders flaky test observations (`yunta metrics flaky`).
#[must_use]
pub fn render_metrics_flaky(res: &MetricsFlakyResult) -> Document {
    if res.tests.is_empty() {
        return titled_doc("Flaky tests").with(prose("No flaky tests recorded."));
    }
    let rows = res
        .tests
        .iter()
        .map(|t| {
            let (state, tone) = if t.quarantined {
                ("quarantined", Tone::Warning)
            } else {
                ("observed", Tone::Muted)
            };
            TableRow::new(vec![
                cell_strong(&t.test_id),
                cell_plain(&t.project_id),
                cell_plain(t.failures.to_string()),
                cell_plain(t.total_runs.to_string()),
                cell_plain(format!(
                    "{:.1}%",
                    f64::from(t.failure_rate_bps) / BASIS_POINTS_DIVISOR
                )),
                cell_toned(tone, state),
            ])
        })
        .collect();
    titled_doc("Flaky tests").with(table_block(
        vec![
            col_left("Test"),
            col_left("Project"),
            col_right("Failures"),
            col_right("Runs"),
            col_right("Rate"),
            col_left("State"),
        ],
        rows,
    ))
}

/// Renders Prometheus export plus summary (`yunta metrics export`).
#[must_use]
pub fn render_metrics_export(res: &MetricsExportResult) -> Document {
    let mut doc = render_metrics_summary(&res.summary);
    if !res.prometheus.trim().is_empty() {
        doc = doc.with(section(
            "OpenMetrics exposition",
            vec![code_block("metrics.prom", None, res.prometheus.trim_end())],
        ));
    }
    doc
}

/// Renders continuous learning signals and clusters (`yunta learning signals`).
#[must_use]
pub fn render_learning_signals(res: &LearningSignalsResult) -> Document {
    let mut doc = titled_doc("Learning signals").with(kv_block(vec![
        kv("signals", res.signals.len().to_string()),
        kv("clusters", res.clusters.len().to_string()),
    ]));
    if !res.signals.is_empty() {
        let rows = res
            .signals
            .iter()
            .map(|s| {
                TableRow::new(vec![
                    cell_plain(s.signal_seq.to_string()),
                    cell_strong(learning_signal_label(s.kind)),
                    cell_plain(&s.area),
                    cell_plain(&s.run_id),
                ])
            })
            .collect();
        doc = doc.with(table_block(
            vec![
                col_right("Seq"),
                col_left("Kind"),
                col_left("Area"),
                col_left("Run"),
            ],
            rows,
        ));
    }
    doc
}

/// Renders learning Draft PR proposals (`yunta learning proposals`).
#[must_use]
pub fn render_learning_proposals(res: &LearningProposalsResult) -> Document {
    if res.proposals.is_empty() {
        return titled_doc("Learning proposals").with(prose("No learning proposals recorded."));
    }
    let rows = res
        .proposals
        .iter()
        .map(|p| {
            TableRow::new(vec![
                cell_strong(&p.proposal_id),
                cell_toned(tone_of(p.status.mark()), p.status.word()),
                cell_plain(format!("{}:{}", p.target_source_id, p.target_path)),
                cell_plain(&p.title),
            ])
        })
        .collect();
    titled_doc("Learning proposals").with(table_block(
        vec![
            col_left("Proposal"),
            col_left("Status"),
            col_left("Target"),
            col_left("Title"),
        ],
        rows,
    ))
}

/// Renders a single learning proposal (`yunta learning dismiss`).
#[must_use]
pub fn render_learning_proposal(p: &LearningProposal) -> Document {
    let mut rows = vec![
        kv_code("proposal", &p.proposal_id),
        kv("status", p.status.word()),
        kv_code(
            "target",
            format!("{}:{}", p.target_source_id, p.target_path),
        ),
        kv("title", &p.title),
        kv("summary", &p.summary),
    ];
    if let Some(url) = &p.pr_url {
        rows.push(kv_code("pull request", url));
    }
    titled_doc("Learning proposal").with(kv_block(rows))
}

/// Renders a manual learning cycle trigger (`yunta learning trigger`).
#[must_use]
pub fn render_learning_trigger(res: &LearningTriggerResult) -> Document {
    titled_doc("Learning cycle").with(kv_block(vec![
        kv("clusters considered", res.clusters_considered.to_string()),
        kv("proposals opened", res.proposals_opened.len().to_string()),
        kv("skipped cooldown", res.skipped_cooldown.to_string()),
    ]))
}

/// Renders the PR-only merge queue (`yunta merge-queue status`).
#[must_use]
pub fn render_merge_queue_status(view: &MergeQueueStatusView) -> Document {
    let doc = titled_doc("Merge queue").with(kv_block(vec![
        kv("mode", merge_queue_mode_label(view.mode)),
        kv("paused", if view.paused { "yes" } else { "no" }),
        kv(
            "items",
            Breakdown::of(view.items.iter().map(|item| item.state)).total_says(("item", "items")),
        ),
    ]));
    if view.items.is_empty() {
        return doc.with(prose("Merge queue is empty."));
    }
    let rows = view
        .items
        .iter()
        .map(|item| {
            TableRow::new(vec![
                cell_strong(&item.item_id),
                cell_plain(format!("#{}", item.pr_number)),
                cell_toned(tone_of(item.state.mark()), item.state.word()),
                cell_plain(format!("{} -> {}", item.branch_name, item.target_branch)),
            ])
        })
        .collect();
    doc.with(table_block(
        vec![
            col_left("Item"),
            col_right("PR"),
            col_left("State"),
            col_left("Branch"),
        ],
        rows,
    ))
}

/// Renders one merge queue item (`enqueue`, `pause`, `resume`, `evict`).
#[must_use]
pub fn render_merge_queue_item(item: &MergeQueueItem) -> Document {
    let mut rows = vec![
        kv_code("item", &item.item_id),
        kv_code("project", &item.project_id),
        kv("pull request", format!("#{}", item.pr_number)),
        kv_code("run", &item.run_id),
        kv_code("branch", &item.branch_name),
        kv_code("target", &item.target_branch),
        kv("state", item.state.word()),
        kv("repairs", item.repair_count.to_string()),
    ];
    if let Some(sha) = &item.merge_sha {
        rows.push(kv_code("merge sha", sha));
    }
    titled_doc("Merge queue item").with(kv_block(rows))
}

/// Renders merge queue rejudgment receipt verification (`yunta verify --queue-item`).
#[must_use]
pub fn render_merge_queue_verify(res: &MergeQueueVerifyResult) -> Document {
    let mut rows = vec![
        kv_code("item", &res.item.item_id),
        kv("verdict", if res.ok { "verified" } else { "invalid" }),
        kv("state", res.item.state.word()),
        kv("events", res.events.len().to_string()),
    ];
    if let Some(receipt) = &res.rejudgment_receipt {
        rows.push(kv_code("parent receipt", receipt.parent_receipt.as_str()));
        rows.push(kv_code("head sha", &receipt.head_sha));
    }
    let mut doc = titled_doc("Merge queue verification").with(kv_block(rows));
    for p in &res.problems {
        doc = doc.with(problem_callout(p, None));
    }
    doc
}

/// Renders one multi-repository initiative (`yunta initiative get|start|pause|resume|define`).
#[must_use]
pub fn render_initiative(view: &InitiativeView) -> Document {
    let mut facts = vec![kv("state", view.state.word())];
    if !view.description.trim().is_empty() {
        facts.push(kv("description", &view.description));
    }
    let mut doc = titled_doc(format!("Initiative {}", view.id)).with(kv_block(facts));
    if view.stages.is_empty() {
        return doc.with(prose("No stages defined."));
    }
    let rows = view
        .stages
        .iter()
        .map(|s| {
            let target = match s
                .operation
                .as_deref()
                .map(str::trim)
                .filter(|o| !o.is_empty())
            {
                Some(op) => format!("operation: {op}"),
                None if !s.workflow.trim().is_empty() => s.workflow.clone(),
                None => "-".to_string(),
            };
            let word = Answerer::Unknown.word_of(&s.status);
            let status = match s.operation_status {
                Some(operation) => {
                    let operation = Answerer::Unknown.word_of(&operation);
                    format!("{word} (operation: {operation})")
                }
                None => word.to_string(),
            };
            TableRow::new(vec![
                cell_strong(&s.id),
                cell_plain(&s.project_id),
                cell_plain(target),
                cell_toned(tone_of(s.status.mark()), status),
            ])
        })
        .collect();
    doc = doc.with(table_block(
        vec![
            col_left("Stage"),
            col_left("Project"),
            col_left("Workflow / Operation"),
            col_left("Status"),
        ],
        rows,
    ));

    let mut details = Vec::new();
    for s in &view.stages {
        if let Some(run_id) = s.run_id.as_deref().filter(|v| !v.is_empty()) {
            details.push(kv_code(format!("{} run", s.id), run_id));
        }
        if let Some(work_id) = s.work_item_id.as_deref().filter(|v| !v.is_empty()) {
            details.push(kv_code(format!("{} work item", s.id), work_id));
        }
        if let Some(pr_url) = s.pr_url.as_deref().filter(|v| !v.is_empty()) {
            details.push(kv_code(format!("{} pull request", s.id), pr_url));
        }
        if let Some(merge_sha) = s.merge_sha.as_deref().filter(|v| !v.is_empty()) {
            details.push(kv_code(format!("{} merge sha", s.id), merge_sha));
        }
        for (k, v) in &s.outputs {
            details.push(kv_code(format!("{} output {k}", s.id), v));
        }
        if let Some(reason) = s.failure_reason.as_deref().filter(|v| !v.trim().is_empty()) {
            details.push(kv(format!("{} failure", s.id), reason));
        }
    }
    if !details.is_empty() {
        doc = doc.with(section("Stage details", vec![kv_block(details)]));
    }
    doc
}

/// Renders static initiative DAG check (`yunta initiative check`).
#[must_use]
pub fn render_initiative_check(res: &InitiativeCheckResult) -> Document {
    if res.ok {
        return titled_doc("Initiative check")
            .with(prose("Initiative check passed with zero errors."));
    }
    let mut doc = titled_doc("Initiative check failed");
    for e in &res.errors {
        doc = doc.with(problem_callout(e, Some("update initiative spec")));
    }
    doc
}

/// Renders all defined initiatives (`yunta initiative list`).
#[must_use]
pub fn render_initiative_list(res: &InitiativeListResult) -> Document {
    if res.initiatives.is_empty() {
        return titled_doc("Initiatives").with(prose("No initiatives defined."));
    }
    let rows = res
        .initiatives
        .iter()
        .map(|i| {
            TableRow::new(vec![
                cell_strong(&i.id),
                cell_toned(tone_of(i.state.mark()), i.state.word()),
                cell_plain(i.stages.len().to_string()),
                cell_plain(&i.description),
            ])
        })
        .collect();
    titled_doc("Initiatives").with(table_block(
        vec![
            col_left("Initiative"),
            col_left("State"),
            col_right("Stages"),
            col_left("Description"),
        ],
        rows,
    ))
}

/// Renders initiative abort with any required compensation reverts (`yunta initiative abort`).
#[must_use]
pub fn render_initiative_abort(res: &InitiativeAbortResult) -> Document {
    let mut doc = render_initiative(&res.initiative);
    if !res.compensation_reverts.is_empty() {
        let rows = res
            .compensation_reverts
            .iter()
            .map(|(stage, sha)| kv_code(stage, sha))
            .collect();
        doc = doc.with(section_toned(
            Tone::Warning,
            "Compensation reverts required",
            vec![kv_block(rows)],
        ));
    }
    doc
}

/// Renders deployment status correlation (`yunta deployment status`).
#[must_use]
pub fn render_deployment_status(res: &DeploymentStatusResult) -> Document {
    titled_doc("Deployment status").with(kv_block(vec![
        kv_code("project", &res.record.project_id),
        kv("environment", &res.record.environment),
        kv_code("merge sha", &res.record.merge_sha),
        kv("outcome", res.record.outcome.word()),
        kv("demoted packs", res.demoted_packs.to_string()),
    ]))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::{json, Value};
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;

    use super::*;

    /// The answer says each place the work of an item went to: the runs, and what has none.
    ///
    /// Reached by: `crates/protocol/src/methods.rs`
    #[test]
    fn an_item_reads_as_the_runs_it_has_and_the_places_without_one() {
        let run = |project: &str, workspace: Option<&str>, started: bool, gated: bool| {
            json!({
                "run_id": "01J00000000000000000000009", "project": project, "workspace": workspace,
                "workflow": "yunta/fix", "started": started, "gated_untrusted": gated,
                "occurrence_count": if started { 1 } else { 2 }, "effective_level": "full_evidence",
            })
        };
        let drawn = |answer: Value| {
            let page = render_ingestion_submit(&serde_json::from_value(answer).unwrap());
            let (theme, plain) = (Theme::dark(), ColorDepth::Plain);
            Terminal::new(120, theme, plain, GlyphSet::Unicode, false).draw(&page)
        };

        let page = drawn(json!({
            "runs": [run("shop", None, false, false), run("mobile", Some("apps"), true, true)],
            "refused": [{
                "project": "docs", "workflow": "write",
                "error": { "code": "not_found", "rule": "not_found", "problem": "No workflow `write`." },
            }],
        }));
        for words in [
            "1 started, 1 joined, 1 refused",
            "mobile (apps)",
            "started, waits for approval",
            "No workflow `write`.",
        ] {
            assert!(page.contains(words), "`{words}` is missing in:\n{page}");
        }
        let nothing = drawn(json!({ "runs": [], "refused": [] }));
        assert!(nothing.contains("nothing new to do"), "{nothing}");
    }
}
