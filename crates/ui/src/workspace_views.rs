//! 3-layer calm workspace destinations (`Today`, `Work`, `Health`, `Knowledge`,
//! and 3-scope `Settings`), calm graphical shell chrome, and Layer 3 evidence
//! drawer rendering shared across Web, Desktop, and Terminal postures.

use surco_core::boxes::ChartKind;
use surco_core::components::{
    Chart, ChartEntry, Code, Cohort, Fields, Heading, Prose, Section, SummaryStrip,
};
use surco_core::{Doc, Line, Stroke, Tone};
use yunta_domain::event::RunStatus;
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::{KnowledgeSourceKind, KnowledgeSourceSpec};
use yunta_domain::learning::{LearningProposal, LearningProposalStatus};
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_protocol::methods::{KnowledgeSearchHit, MergeQueueStatusView, PolicyStatusView};
use yunta_protocol::views::RunView;

use crate::controls::{ActionBar, ActionButton, NamedField, NamedTextArea, PickItem, PickList};

/// Maximum immediate waiting decisions surfaced on `Today` (Layer 1 Glance).
pub const MAX_TODAY_DECISIONS: usize = 3;

/// Divisor converting basis points (`10_000` = `100.0%`) into whole percentage points.
const BPS_PER_PERCENT: u32 = 100;

/// Divisor converting integer cents into whole currency units for economics display.
const CENTS_PER_DOLLAR: u64 = 100;

/// Default multi-line height in rows for editable YAML configuration areas.
const CONFIG_TEXTAREA_ROWS: usize = 10;

/// Active scope inside the `Settings` destination (`Person · Project · Organization`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SettingsScope {
    #[default]
    Person,
    Project,
    Organization,
}

impl SettingsScope {
    /// Cycles to the next settings scope (`Person -> Project -> Organization -> Person`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Person => Self::Project,
            Self::Project => Self::Organization,
            Self::Organization => Self::Person,
        }
    }

    /// Human label for the scope tab.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Person => "Person",
            Self::Project => "Project",
            Self::Organization => "Organization",
        }
    }
}

/// On-demand Layer 3 evidence drawer keeping the exact triggering `PartId` so
/// closing the drawer always restores focus cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceDrawerState {
    pub title: String,
    pub origin_part_id: String,
    pub body: String,
}

/// Renders the calm single-row graphical navigation chrome bar (`Today`, `Work`,
/// `Health`, `Knowledge`, `Editor`, `Settings`) mounted in `Screen.chrome` on Web
/// and Desktop hosts. Hides `Health` when organization policy disables metrics.
#[must_use]
pub fn render_workspace_chrome(
    active_route: &str,
    pending_decisions: usize,
    metrics_allowed: bool,
) -> Doc {
    let today_label = if pending_decisions > 0 {
        format!("Today ({pending_decisions})")
    } else {
        "Today".to_string()
    };
    let mut buttons = vec![
        ActionButton::new("nav-today", today_label, Stroke::Char('1'))
            .primary(active_route == "/today" || active_route == "/"),
        ActionButton::new("nav-work", "Work", Stroke::Char('2'))
            .primary(active_route == "/work" || active_route.starts_with("/runs")),
    ];
    if metrics_allowed {
        buttons.push(
            ActionButton::new("nav-health", "Health", Stroke::Char('3'))
                .primary(active_route == "/health"),
        );
    }
    buttons.push(
        ActionButton::new("nav-knowledge", "Knowledge", Stroke::Char('4'))
            .primary(active_route == "/knowledge"),
    );
    buttons.push(
        ActionButton::new("nav-editor", "Editor", Stroke::Char('e'))
            .primary(active_route == "/editor"),
    );
    buttons.push(
        ActionButton::new("nav-settings", "Settings", Stroke::Char(','))
            .primary(active_route == "/settings"),
    );
    Doc::new().with(ActionBar::new(buttons))
}

/// Renders the body of an active Layer 3 evidence drawer with an explicit close button.
#[must_use]
pub fn render_evidence_drawer_doc(drawer: &EvidenceDrawerState) -> Doc {
    Doc::new()
        .with(Prose::new(drawer.body.clone()))
        .with(ActionBar::new([ActionButton::new(
            "drawer-close",
            "Close drawer",
            Stroke::Decline,
        )]))
}

/// Renders the `Today` destination (Layer 1 Glance): at most [`MAX_TODAY_DECISIONS`]
/// selectable waiting decisions, an explicit `"Inspect evidence"` trigger for the
/// Layer 3 drawer, plus one quiet activity line, or a calm `"All caught up"` state.
#[must_use]
pub fn render_today_doc(runs: &[RunView], selected_idx: usize) -> Doc {
    let waiting: Vec<&RunView> = runs
        .iter()
        .filter(|r| r.decisions.iter().any(|d| d.open))
        .collect();
    let active_count = runs
        .iter()
        .filter(|r| r.status == RunStatus::Running)
        .count();
    let finished_count = runs
        .iter()
        .filter(|r| r.status == RunStatus::Finished)
        .count();

    let mut doc = Doc::new().with(Heading::new("Today"));

    if waiting.is_empty() {
        doc = doc
            .with(Prose::new(
                "All caught up. Zero decisions wait on your review.",
            ))
            .with(ActionBar::new([
                ActionButton::new("nav-work", "Open work", Stroke::Char('2')),
                ActionButton::new("nav-editor", "Edit workflow", Stroke::Char('e')),
            ]));
    } else {
        let shown: Vec<&RunView> = waiting.iter().copied().take(MAX_TODAY_DECISIONS).collect();
        let clamped_sel = selected_idx.min(shown.len().saturating_sub(1));
        let mut items = Vec::with_capacity(shown.len());
        for (idx, run) in shown.iter().enumerate() {
            let dec_summary = run
                .decisions
                .iter()
                .find(|d| d.open)
                .map(|d| format!("waiting on {} ({})", d.node, d.id))
                .unwrap_or_else(|| "waiting on open decision".to_string());
            items.push(
                PickItem::new(
                    format!("today-decision-{idx}"),
                    format!("{} - {}", run.workflow, run.id),
                    dec_summary,
                    idx == clamped_sel,
                )
                .tone(Tone::NeedsYou),
            );
        }
        doc = doc
            .with(Prose::new(format!(
                "Decisions waiting on you (showing {} of {}):",
                shown.len(),
                waiting.len()
            )))
            .with(PickList::new(items))
            .with(ActionBar::new([
                ActionButton::new("today-open-decision", "Review decision", Stroke::Enter)
                    .primary(true),
                ActionButton::new(
                    "today-inspect-evidence",
                    "Inspect evidence",
                    Stroke::Char('i'),
                ),
            ]));
    }

    doc = doc.with(Prose::new(format!(
        "Factory activity: {active_count} running, {finished_count} completed receipts."
    )));
    doc
}

/// Filters `runs` for the `Work` destination matching workflow name, run id,
/// run status label (`running`, `waiting`, `stopped`, `finished`, `closed`), or request text.
#[must_use]
pub fn filter_work_runs<'a>(runs: &'a [RunView], filter: &str) -> Vec<&'a RunView> {
    let query = filter.trim().to_ascii_lowercase();
    runs.iter()
        .filter(|r| {
            if query.is_empty() {
                return true;
            }
            let status_s = match r.status {
                RunStatus::Running => "running",
                RunStatus::Waiting => "waiting",
                RunStatus::Stopped => "stopped",
                RunStatus::Finished => "finished",
                RunStatus::Closed => "closed",
            };
            r.workflow.as_str().to_ascii_lowercase().contains(&query)
                || r.id.as_str().to_ascii_lowercase().contains(&query)
                || status_s.contains(&query)
                || r.request
                    .as_deref()
                    .is_some_and(|req| req.to_ascii_lowercase().contains(&query))
        })
        .collect()
}

/// Renders the `Work` destination: filterable selectable runs list, checkpoint recovery
/// banners for recovered runs, PR-only Merge Queue, and multi-repository Initiatives.
#[must_use]
pub fn render_work_doc(
    runs: &[RunView],
    filter: &str,
    selected_idx: usize,
    merge_queue: Option<&MergeQueueStatusView>,
    initiatives: &[InitiativeView],
) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Work")).with(NamedField::new(
        "work-filter",
        "Filter",
        filter,
        "Filter by workflow, run id, status, or request",
    ));

    let filtered = filter_work_runs(runs, filter);

    if filtered.is_empty() {
        doc = doc.with(Prose::new("No runs match the current filter."));
    } else {
        let clamped_sel = selected_idx.min(filtered.len().saturating_sub(1));
        let mut items = Vec::with_capacity(filtered.len());
        for (idx, run) in filtered.iter().enumerate() {
            let (status_label, tone) = match run.status {
                RunStatus::Running => ("running", Tone::Running),
                RunStatus::Waiting => ("waiting", Tone::NeedsYou),
                RunStatus::Stopped => ("stopped", Tone::Caution),
                RunStatus::Finished => ("finished", Tone::Done),
                RunStatus::Closed => ("closed", Tone::Muted),
            };
            items.push(
                PickItem::new(
                    format!("work-run-{idx}"),
                    format!("{} ({})", run.workflow, run.id),
                    status_label,
                    idx == clamped_sel,
                )
                .tone(tone),
            );
        }
        doc = doc.with(PickList::new(items));

        for run in &filtered {
            if let Some(rec) = &run.worker_recovery {
                doc.extend(render_checkpoint_recovery_banner(
                    run.id.as_str(),
                    &rec.lost_worker,
                    &rec.resumed_worker,
                    &rec.checkpoint_digest,
                    rec.interrupted_non_repeatable,
                ));
            }
        }
    }

    if let Some(mq) = merge_queue {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Merge Queue"))
                .with_doc(render_merge_queue_doc(mq)),
        );
    }

    if !initiatives.is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Initiatives"))
                .with_doc(render_initiatives_doc(initiatives)),
        );
    }

    doc
}

/// Renders the `Health` destination with real Surco [`SummaryStrip`] and four-quadrant
/// [`Chart`] visualizations driven exclusively by [`MetricsSummaryView`] and
/// [`FlakyTestRecord`]s while respecting `policy.metrics_allowed` and
/// `policy.metrics_groups_deny`.
#[must_use]
pub fn render_health_doc(
    policy: Option<&PolicyStatusView>,
    runs: &[RunView],
    summary: Option<&MetricsSummaryView>,
    flaky: &[FlakyTestRecord],
) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Health"));
    if policy.is_some_and(|p| p.active && !p.policy.metrics_allowed) {
        return doc.with(Prose::new(
            "Organization metrics are disabled by policy. Zero aggregate telemetry is collected.",
        ));
    }
    let denied: &[String] = policy
        .filter(|p| p.active)
        .map(|p| p.policy.metrics_groups_deny.as_slice())
        .unwrap_or(&[]);

    let running = runs
        .iter()
        .filter(|r| r.status == RunStatus::Running)
        .count() as u64;
    let waiting = runs
        .iter()
        .filter(|r| r.status == RunStatus::Waiting)
        .count() as u64;
    let finished = runs
        .iter()
        .filter(|r| r.status == RunStatus::Finished)
        .count() as u64;
    let stopped = runs
        .iter()
        .filter(|r| r.status == RunStatus::Stopped)
        .count() as u64;
    let total_runs = runs.len() as u64;

    if total_runs > 0 {
        doc = doc.with(SummaryStrip::new(
            total_runs,
            "runs",
            [
                Cohort::new("running", running, Tone::Running).pick("health-cohort-running"),
                Cohort::new("waiting", waiting, Tone::NeedsYou).pick("health-cohort-waiting"),
                Cohort::new("finished", finished, Tone::Done).pick("health-cohort-finished"),
                Cohort::new("stopped", stopped, Tone::Caution).pick("health-cohort-stopped"),
            ],
        ));
    }

    let Some(metrics) = summary else {
        return doc.with(Prose::new("Loading metrics summary from the daemon..."));
    };

    let mut rendered_any = false;

    if !denied.iter().any(|g| g == "flow") {
        if let Some(flow) = &metrics.flow {
            rendered_any = true;
            let flow_chart = Chart::new(
                ChartKind::HorizontalBars,
                "Flow",
                "runs",
                [
                    ChartEntry::new(
                        "Running",
                        flow.running_runs as f64,
                        format!("{}", flow.running_runs),
                        Tone::Running,
                    ),
                    ChartEntry::new(
                        "Waiting",
                        flow.waiting_runs as f64,
                        format!("{}", flow.waiting_runs),
                        Tone::NeedsYou,
                    ),
                    ChartEntry::new(
                        "Finished",
                        flow.finished_runs as f64,
                        format!("{}", flow.finished_runs),
                        Tone::Done,
                    ),
                    ChartEntry::new(
                        "Delivered",
                        flow.delivered_runs as f64,
                        format!("{}", flow.delivered_runs),
                        Tone::Strong,
                    ),
                ],
            )
            .denominator(format!("{} total runs", flow.total_runs));
            doc = doc.with(flow_chart).with(Fields::new().push_if(
                "Median run duration",
                format!("{} ms", flow.median_duration_ms),
            ));
        }
    }

    if !denied.iter().any(|g| g == "quality_rework") {
        if let Some(qr) = &metrics.quality_rework {
            rendered_any = true;
            let clean_pct = qr.clean_delivery_rate_bps / BPS_PER_PERCENT;
            let qr_chart = Chart::new(
                ChartKind::HorizontalBars,
                "Quality & Rework",
                "count",
                [
                    ChartEntry::new(
                        "Reroutes",
                        qr.total_reroutes as f64,
                        format!("{}", qr.total_reroutes),
                        Tone::Caution,
                    ),
                    ChartEntry::new(
                        "Open findings",
                        qr.open_findings as f64,
                        format!("{}", qr.open_findings),
                        Tone::NeedsYou,
                    ),
                    ChartEntry::new(
                        "Quarantined flaky",
                        qr.quarantined_flaky_tests as f64,
                        format!("{}", qr.quarantined_flaky_tests),
                        Tone::Failed,
                    ),
                ],
            )
            .denominator(format!("{clean_pct}% clean delivery rate"));
            doc = doc.with(qr_chart);
            if !flaky.is_empty() {
                let mut f_fields = Fields::new();
                for rec in flaky {
                    let pct = rec.failure_rate_bps / BPS_PER_PERCENT;
                    let badge = if rec.quarantined {
                        "quarantined"
                    } else {
                        "tracking"
                    };
                    f_fields = f_fields.push_if(
                        format!("{}/{}", rec.project_id, rec.test_id),
                        format!(
                            "{}/{} failed ({pct}%, {badge})",
                            rec.failures, rec.total_runs
                        ),
                    );
                }
                doc = doc.with(
                    Section::new(Line::new().push(Tone::Strong, "Flaky Tests")).with(f_fields),
                );
            }
        }
    }

    if !denied.iter().any(|g| g == "harness_health") {
        if let Some(hh) = &metrics.harness_health {
            rendered_any = true;
            let hh_chart = Chart::new(
                ChartKind::HorizontalBars,
                "Harness Health",
                "count",
                [
                    ChartEntry::new(
                        "Confined runs",
                        hh.confined_runs as f64,
                        format!("{}", hh.confined_runs),
                        Tone::Done,
                    ),
                    ChartEntry::new(
                        "Untrusted gated",
                        hh.untrusted_gated_runs as f64,
                        format!("{}", hh.untrusted_gated_runs),
                        Tone::NeedsYou,
                    ),
                    ChartEntry::new(
                        "Policy refusals",
                        hh.policy_refusals as f64,
                        format!("{}", hh.policy_refusals),
                        Tone::Caution,
                    ),
                    ChartEntry::new(
                        "Engine faults",
                        hh.engine_faults as f64,
                        format!("{}", hh.engine_faults),
                        Tone::Failed,
                    ),
                ],
            );
            doc = doc.with(hh_chart);
        }
    }

    if !denied.iter().any(|g| g == "economics") {
        if let Some(econ) = &metrics.economics {
            rendered_any = true;
            let dollars = econ.estimated_cost_cents / CENTS_PER_DOLLAR;
            let cents = econ.estimated_cost_cents % CENTS_PER_DOLLAR;
            let econ_chart = Chart::new(
                ChartKind::HorizontalBars,
                "Cost / Economics",
                "tokens",
                [
                    ChartEntry::new(
                        "Weighted tokens",
                        econ.total_weighted_tokens as f64,
                        format!("{}", econ.total_weighted_tokens),
                        Tone::Strong,
                    ),
                    ChartEntry::new(
                        "Cache read tokens",
                        econ.total_cache_read_tokens as f64,
                        format!("{}", econ.total_cache_read_tokens),
                        Tone::Done,
                    ),
                    ChartEntry::new(
                        "Avg per run",
                        econ.avg_weighted_tokens_per_run as f64,
                        format!("{}", econ.avg_weighted_tokens_per_run),
                        Tone::Running,
                    ),
                ],
            )
            .denominator(format!("${dollars}.{cents:02} estimated"));
            doc = doc.with(econ_chart);
        }
    }

    if !rendered_any {
        doc = doc.with(Prose::new(
            "All metrics quadrants are restricted by organization policy.",
        ));
    }

    doc
}

/// Renders the `Knowledge` destination (federated sources, interactive search,
/// clickable search hits opening in Layer 3 drawer, sync action, and learning
/// proposals with live dismiss controls).
#[must_use]
pub fn render_knowledge_doc(
    policy: Option<&PolicyStatusView>,
    sources: &[KnowledgeSourceSpec],
    search_query: &str,
    hits: &[KnowledgeSearchHit],
    proposals: &[LearningProposal],
    selected_hit: usize,
) -> Doc {
    let mut doc = Doc::new()
        .with(Heading::new("Knowledge"))
        .with(NamedField::new(
            "knowledge-search",
            "Search knowledge",
            search_query,
            "Type query and pick Search",
        ))
        .with(ActionBar::new([
            ActionButton::new("knowledge-search-go", "Search", Stroke::Enter).primary(true),
            ActionButton::new("knowledge-sync", "Sync sources", Stroke::Char('s')),
        ]));

    let mut source_fields = Fields::new();
    if sources.is_empty() {
        source_fields = source_fields.push_if("Mounted sources", "none configured yet");
    } else {
        for src in sources {
            let kind = match src.kind {
                KnowledgeSourceKind::Local => "local",
                KnowledgeSourceKind::Git => "git",
                KnowledgeSourceKind::Rag => "rag",
            };
            let pin = src
                .pinned_sha
                .as_deref()
                .map(|s| {
                    let short = s.get(..8).unwrap_or(s);
                    format!(" @ {short}")
                })
                .unwrap_or_default();
            let req = if src.required { ", required" } else { "" };
            source_fields = source_fields.push_if(
                src.source_id.clone(),
                format!("{kind} (precedence {}{req}){pin}", src.precedence),
            );
        }
    }
    doc = doc.with(Section::new(Line::new().push(Tone::Strong, "Sources")).with(source_fields));

    if !hits.is_empty() {
        let clamped = selected_hit.min(hits.len().saturating_sub(1));
        let pick_items: Vec<PickItem> = hits
            .iter()
            .enumerate()
            .map(|(idx, hit)| {
                PickItem::new(
                    format!("knowledge-hit-{idx}"),
                    format!("{}:{}", hit.source_id, hit.path),
                    hit.snippet.clone(),
                    idx == clamped,
                )
            })
            .collect();
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Search Results"))
                .with(PickList::new(pick_items)),
        );
    }

    let learning_disabled = policy.is_some_and(|p| p.active && !p.policy.learning_allowed);
    if learning_disabled {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Learning Proposals")).with(Prose::new(
                "Learning loop is disabled by organization policy.",
            )),
        );
    } else if proposals.is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Learning Proposals"))
                .with(Prose::new("Ready. Zero pending draft proposals.")),
        );
    } else {
        let mut prop_fields = Fields::new();
        let mut dismiss_buttons = Vec::new();
        for (idx, prop) in proposals.iter().enumerate() {
            let status_s = match prop.status {
                LearningProposalStatus::DraftPrOpen => "draft_pr_open",
                LearningProposalStatus::Merged => "merged",
                LearningProposalStatus::Dismissed => "dismissed",
                LearningProposalStatus::EvaluatedEffective => "effective",
                LearningProposalStatus::EvaluatedConfounded => "confounded",
                LearningProposalStatus::Reverted => "reverted",
            };
            prop_fields = prop_fields.push_if(
                format!("{} ({})", prop.title, prop.proposal_id),
                format!(
                    "{}:{} [{status_s}]",
                    prop.target_source_id, prop.target_path
                ),
            );
            if prop.status == LearningProposalStatus::DraftPrOpen {
                dismiss_buttons.push(ActionButton::new(
                    format!("learning-dismiss-{idx}"),
                    format!("Dismiss {}", prop.proposal_id),
                    Stroke::Char('d'),
                ));
            }
        }
        let mut sec =
            Section::new(Line::new().push(Tone::Strong, "Learning Proposals")).with(prop_fields);
        if !dismiss_buttons.is_empty() {
            sec = sec.with(ActionBar::new(dismiss_buttons));
        }
        doc = doc.with(sec);
    }

    doc
}

/// Renders the 3-scope `Settings` destination (`Person · Project · Organization`)
/// with interactive scope buttons, editable YAML text area, and compare-and-swap save.
#[must_use]
pub fn render_settings_doc(
    scope: SettingsScope,
    config_source: &str,
    config_revision: Option<&str>,
    config_loaded: bool,
    editing_line: Option<&str>,
    policy: Option<&PolicyStatusView>,
) -> Doc {
    let mut doc = Doc::new()
        .with(Heading::new(format!("Settings - {}", scope.label())))
        .with(ActionBar::new([
            ActionButton::new("settings-scope-person", "Person", Stroke::Tab)
                .primary(scope == SettingsScope::Person),
            ActionButton::new("settings-scope-project", "Project", Stroke::Tab)
                .primary(scope == SettingsScope::Project),
            ActionButton::new("settings-scope-org", "Organization", Stroke::Tab)
                .primary(scope == SettingsScope::Organization),
        ]));

    let revision_display = if !config_loaded {
        "loading...".to_string()
    } else if let Some(rev) = config_revision {
        rev.get(..12).unwrap_or(rev).to_string()
    } else {
        "absent (new file)".to_string()
    };

    match scope {
        SettingsScope::Person => {
            let mut fields = Fields::new()
                .push_if("Scope", "Person (~/.yunta/config.yaml)")
                .push_if("Revision", revision_display)
                .push_if("Config lines", config_source.lines().count().to_string())
                .push_if("Appearance", "Follows host theme and reduced motion");
            if let Some(draft) = editing_line {
                fields = fields.push_if("Append YAML line", format!("{draft}_"));
            }
            doc = doc
                .with(fields)
                .with(ActionBar::new([
                    ActionButton::new("settings-save", "Save config", Stroke::Char('w'))
                        .primary(true),
                    ActionButton::new("settings-refresh", "Refresh", Stroke::Char('r')),
                ]))
                .with(NamedTextArea::new(
                    "settings-yaml",
                    "Person config.yaml",
                    config_source,
                    "version: 1",
                    CONFIG_TEXTAREA_ROWS,
                ));
            if config_loaded && !config_source.trim().is_empty() {
                doc = doc.with(Code::whole("config.yaml", None, config_source));
            }
        }
        SettingsScope::Project => {
            let ceiling_note = policy
                .filter(|p| p.active)
                .map(|p| {
                    if p.policy.models_allow.is_empty() {
                        "active org policy (all models allowed)".to_string()
                    } else {
                        format!("capped by org policy: {}", p.policy.models_allow.join(", "))
                    }
                })
                .unwrap_or_else(|| "no organization ceiling active".to_string());
            let mut fields = Fields::new()
                .push_if("Scope", "Project (.yunta/config.yaml via config.save)")
                .push_if("Revision", revision_display)
                .push_if("Organization ceiling", ceiling_note)
                .push_if("Config lines", config_source.lines().count().to_string());
            if let Some(draft) = editing_line {
                fields = fields.push_if("Append YAML line", format!("{draft}_"));
            }
            doc = doc
                .with(fields)
                .with(ActionBar::new([
                    ActionButton::new("settings-save", "Save config", Stroke::Char('w'))
                        .primary(true),
                    ActionButton::new("settings-refresh", "Refresh", Stroke::Char('r')),
                ]))
                .with(NamedTextArea::new(
                    "settings-yaml",
                    "Project .yunta/config.yaml",
                    config_source,
                    "version: 1",
                    CONFIG_TEXTAREA_ROWS,
                ));
            if config_loaded && !config_source.trim().is_empty() {
                doc = doc.with(Code::whole(".yunta/config.yaml", None, config_source));
            }
        }
        SettingsScope::Organization => {
            if let Some(p) = policy.filter(|s| s.active) {
                let models = if p.policy.models_allow.is_empty() {
                    "unrestricted".to_string()
                } else {
                    p.policy.models_allow.join(", ")
                };
                doc = doc.with(
                    Fields::new()
                        .push_if("Policy status", "active (signed Ed25519 bundle)")
                        .push_if("Allowed models", models)
                        .push_if(
                            "No self approval",
                            if p.policy.no_self_approval {
                                "yes"
                            } else {
                                "no"
                            },
                        )
                        .push_if(
                            "Metrics allowed",
                            if p.policy.metrics_allowed {
                                "yes"
                            } else {
                                "no"
                            },
                        )
                        .push_if(
                            "Learning allowed",
                            if p.policy.learning_allowed {
                                "yes"
                            } else {
                                "no"
                            },
                        )
                        .push_if(
                            "Gateway",
                            if p.gateway_enabled {
                                "enabled"
                            } else {
                                "disabled"
                            },
                        ),
                );
            } else {
                doc = doc.with(Prose::new(
                    "Organization policy is inactive. Administrators can install a signed policy via `policy.save`.",
                ));
            }
            doc = doc.with(ActionBar::new([ActionButton::new(
                "settings-refresh",
                "Refresh",
                Stroke::Char('r'),
            )]));
        }
    }
    doc
}

/// Renders the PR-only Merge Queue destination with target goldens for serialization state,
/// mode (`pr_api_strict` / `external` / `manual_pr_merge`), re-judgment receipts, and re-approval status.
#[must_use]
pub fn render_merge_queue_doc(status: &MergeQueueStatusView) -> Doc {
    let mode_label = match status.mode {
        yunta_domain::merge_queue::MergeQueueMode::PrApiStrict => "pr_api_strict (PR-only)",
        yunta_domain::merge_queue::MergeQueueMode::External => "external (forge merge queue)",
        yunta_domain::merge_queue::MergeQueueMode::ManualPrMerge => "manual_pr_merge",
    };
    let mut doc = Doc::new().with(Heading::new("Merge Queue")).with(
        Fields::new()
            .push_if("Mode", mode_label)
            .push_if(
                "Queue state",
                if status.paused { "paused" } else { "active" },
            )
            .push_if("Items", status.items.len().to_string()),
    );
    if status.items.is_empty() {
        doc = doc.with(Prose::new("No pull requests are currently queued."));
    } else {
        let mut fields = Fields::new();
        for item in &status.items {
            let receipt_flag = if item.rejudgment_receipt.is_some() {
                ", rejudged"
            } else {
                ""
            };
            let reapproval_flag = if item.requires_human_reapproval
                && item.human_approved_sha.as_deref() != Some(item.pr_head_sha.as_str())
            {
                ", awaiting human approval"
            } else {
                ""
            };
            fields = fields.push_if(
                format!("PR #{} ({})", item.pr_number, item.item_id),
                format!(
                    "{} -> {} [{}]{}{}",
                    item.branch_name,
                    item.target_branch,
                    item.state.as_str(),
                    receipt_flag,
                    reapproval_flag
                ),
            );
        }
        doc = doc.with(fields);
    }
    doc
}

/// Renders the checkpoint recovery banner displayed consistently across Web, TUI,
/// and Desktop whenever a run resumed on a surviving worker after `worker_lost`.
#[must_use]
pub fn render_checkpoint_recovery_banner(
    run_id: &str,
    lost_worker: &str,
    resumed_worker: &str,
    checkpoint_digest: &str,
    interrupted_non_repeatable: bool,
) -> Doc {
    let note = if interrupted_non_repeatable {
        "A non-repeatable step with external effects was interrupted; review and resume explicitly."
    } else {
        "Restored clean tree checkpoint on surviving worker and resumed automatically."
    };
    Doc::new()
        .with(Heading::new(format!("Worker Recovery - {run_id}")))
        .with(
            Fields::new()
                .push_if("Lost worker", lost_worker)
                .push_if("Resumed on", resumed_worker)
                .push_if("Checkpoint", checkpoint_digest),
        )
        .with(Prose::new(note))
}

/// Renders the multi-repository `Initiatives` destination in `Work` showing stage DAG
/// state, upstream skips, and compensation badges.
#[must_use]
pub fn render_initiatives_doc(initiatives: &[InitiativeView]) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Initiatives"));
    if initiatives.is_empty() {
        return doc.with(Prose::new("No multi-repository initiatives defined."));
    }
    for init in initiatives {
        let state_s = match init.state {
            yunta_domain::initiative::InitiativeState::Defined => "defined",
            yunta_domain::initiative::InitiativeState::Running => "running",
            yunta_domain::initiative::InitiativeState::Paused => "paused",
            yunta_domain::initiative::InitiativeState::Completed => "completed",
            yunta_domain::initiative::InitiativeState::Aborted => "aborted",
            yunta_domain::initiative::InitiativeState::Failed => "failed",
        };
        doc = doc.with(Heading::new(format!("{} [{}]", init.id, state_s)));
        let mut fields = Fields::new();
        for stage in &init.stages {
            let status_s = match stage.status {
                yunta_domain::initiative::InitiativeStageStatus::Pending => "pending",
                yunta_domain::initiative::InitiativeStageStatus::Running => "running",
                yunta_domain::initiative::InitiativeStageStatus::Succeeded => "succeeded",
                yunta_domain::initiative::InitiativeStageStatus::NoChanges => "no_changes",
                yunta_domain::initiative::InitiativeStageStatus::Skipped => "skipped",
                yunta_domain::initiative::InitiativeStageStatus::Failed => "failed",
                yunta_domain::initiative::InitiativeStageStatus::MergedNeedsCompensation => {
                    "merged_needs_compensation"
                }
            };
            let sha_suffix = stage
                .merge_sha
                .as_deref()
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            fields = fields.push_if(
                format!("{} ({})", stage.id, stage.project_id),
                format!("{} -> {}{}", stage.workflow, status_s, sha_suffix),
            );
        }
        doc = doc.with(fields);
    }
    doc
}

#[cfg(test)]
mod merge_queue_golden_tests {
    use super::*;
    use surco_test::check_plain;
    use yunta_domain::id::Digest;
    use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueItemState, MergeQueueMode};

    #[test]
    fn merge_queue_view_golden_renders_mode_receipt_and_reapproval_badge() {
        let view = MergeQueueStatusView {
            mode: MergeQueueMode::PrApiStrict,
            paused: false,
            items: vec![
                MergeQueueItem {
                    item_id: "mq-default-pr1".into(),
                    project_id: "default".into(),
                    pr_number: 1,
                    run_id: "RUN1".into(),
                    branch_name: "yunta/fix-1".into(),
                    target_branch: "main".into(),
                    pr_head_sha: "sha-1".into(),
                    parent_receipt: Digest::example(),
                    rejudgment_receipt: Some(Digest::example()),
                    state: MergeQueueItemState::Merged,
                    repair_count: 0,
                    requires_human_reapproval: false,
                    human_approved_sha: None,
                    merge_sha: Some("merge-1".into()),
                    eviction_reason: None,
                    updated_at_ms: 1000,
                },
                MergeQueueItem {
                    item_id: "mq-default-pr2".into(),
                    project_id: "default".into(),
                    pr_number: 2,
                    run_id: "RUN2".into(),
                    branch_name: "yunta/fix-2".into(),
                    target_branch: "main".into(),
                    pr_head_sha: "sha-2-repaired".into(),
                    parent_receipt: Digest::example(),
                    rejudgment_receipt: None,
                    state: MergeQueueItemState::AwaitingReapproval,
                    repair_count: 1,
                    requires_human_reapproval: true,
                    human_approved_sha: None,
                    merge_sha: None,
                    eviction_reason: None,
                    updated_at_ms: 2000,
                },
            ],
        };
        let doc = render_merge_queue_doc(&view);
        assert!(check_plain(&doc).is_ok());
        let debug = format!("{doc:?}");
        assert!(debug.contains("Merge Queue"));
        assert!(debug.contains("pr_api_strict (PR-only)"));
        assert!(debug.contains("PR #1 (mq-default-pr1)"));
        assert!(debug.contains("rejudged"));
        assert!(debug.contains("awaiting human approval"));
    }

    #[test]
    fn initiatives_and_checkpoint_recovery_banner_goldens_render_cleanly() {
        let banner = render_checkpoint_recovery_banner(
            "RUN-9",
            "worker-1",
            "worker-2",
            "sha256:abc123",
            false,
        );
        assert!(check_plain(&banner).is_ok());
        let b_dbg = format!("{banner:?}");
        assert!(b_dbg.contains("Worker Recovery - RUN-9"));
        assert!(b_dbg.contains("worker-2"));
        assert!(b_dbg.contains("sha256:abc123"));

        let init_view = yunta_domain::initiative::InitiativeView {
            id: "oidc-rollout".into(),
            description: "Roll out OIDC".into(),
            state: yunta_domain::initiative::InitiativeState::Running,
            stages: vec![
                yunta_domain::initiative::InitiativeStageRuntime {
                    id: "proto".into(),
                    project_id: "acme/proto".into(),
                    workflow: "fragua".into(),
                    status: yunta_domain::initiative::InitiativeStageStatus::Succeeded,
                    run_id: Some("R1".into()),
                    pr_url: Some("https://example.invalid/pull/1".into()),
                    head_sha: Some("h1".into()),
                    merge_sha: Some("m1".into()),
                },
                yunta_domain::initiative::InitiativeStageRuntime {
                    id: "api".into(),
                    project_id: "acme/api".into(),
                    workflow: "fragua".into(),
                    status: yunta_domain::initiative::InitiativeStageStatus::Skipped,
                    run_id: None,
                    pr_url: None,
                    head_sha: None,
                    merge_sha: None,
                },
            ],
            updated_at_ms: 1000,
        };
        let doc = render_initiatives_doc(&[init_view]);
        assert!(check_plain(&doc).is_ok());
        let i_dbg = format!("{doc:?}");
        assert!(i_dbg.contains("Initiatives"));
        assert!(i_dbg.contains("oidc-rollout"));
        assert!(i_dbg.contains("skipped"));
    }
}
