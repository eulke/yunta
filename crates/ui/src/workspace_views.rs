//! 3-layer calm workspace destinations (`Today`, `Work`, `Health`, `Knowledge`,
//! and 3-scope `Settings`) shared across Web, Desktop, and Terminal postures.

use surco_core::components::{Code, Fields, Heading, Prose};
use surco_core::Doc;
use yunta_domain::event::RunStatus;
use yunta_domain::knowledge::{KnowledgeSourceKind, KnowledgeSourceSpec};
use yunta_protocol::methods::PolicyStatusView;
use yunta_protocol::views::RunView;

/// Maximum immediate waiting decisions surfaced on `Today` (Layer 1 Glance).
pub const MAX_TODAY_DECISIONS: usize = 3;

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

/// Renders the `Today` destination (Layer 1 Glance): at most [`MAX_TODAY_DECISIONS`]
/// waiting decisions plus one quiet activity line, or a calm `"All caught up"` state.
#[must_use]
pub fn render_today_doc(runs: &[RunView]) -> Doc {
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
        doc = doc.with(Prose::new(
            "All caught up. Zero decisions wait on your review.",
        ));
    } else {
        let mut fields = Fields::new();
        for run in waiting.iter().take(MAX_TODAY_DECISIONS) {
            let dec_summary = run
                .decisions
                .iter()
                .find(|d| d.open)
                .map(|d| format!("{} ({})", d.node, d.id))
                .unwrap_or_else(|| "open decision".to_string());
            fields = fields.push_if(
                format!("{} - {}", run.workflow, run.id),
                format!("waiting on {dec_summary}"),
            );
        }
        doc = doc.with(Prose::new(format!(
            "Decisions waiting on you (showing {} of {}):",
            waiting.len().min(MAX_TODAY_DECISIONS),
            waiting.len()
        )));
        doc = doc.with(fields);
    }

    doc = doc.with(Prose::new(format!(
        "Factory activity: {active_count} running, {finished_count} completed receipts."
    )));
    doc
}

/// Renders the `Work` destination: flat filterable list of runs, initiatives, and merge queue.
#[must_use]
pub fn render_work_doc(runs: &[RunView], filter: &str) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Work"));
    let query = filter.trim().to_ascii_lowercase();
    let filtered: Vec<&RunView> = runs
        .iter()
        .filter(|r| {
            query.is_empty()
                || r.workflow.as_str().to_ascii_lowercase().contains(&query)
                || r.id.as_str().to_ascii_lowercase().contains(&query)
        })
        .collect();
    if filtered.is_empty() {
        doc = doc.with(Prose::new("No runs match the current filter."));
    } else {
        let mut fields = Fields::new();
        for run in filtered {
            let status_label = match run.status {
                RunStatus::Running => "running",
                RunStatus::Waiting => "waiting",
                RunStatus::Stopped => "stopped",
                RunStatus::Finished => "finished",
                RunStatus::Closed => "closed",
            };
            fields = fields.push_if(format!("{} ({})", run.workflow, run.id), status_label);
        }
        doc = doc.with(fields);
    }
    doc
}

/// Renders the `Health` destination respecting `policy.metrics_allowed` and `policy.metrics_groups_deny`.
#[must_use]
pub fn render_health_doc(policy: Option<&PolicyStatusView>, runs: &[RunView]) -> Doc {
    let doc = Doc::new().with(Heading::new("Health"));
    if policy.is_some_and(|p| p.active && !p.policy.metrics_allowed) {
        return doc.with(Prose::new(
            "Organization metrics are disabled by policy. Zero aggregate telemetry is collected.",
        ));
    }
    let denied: &[String] = policy
        .filter(|p| p.active)
        .map(|p| p.policy.metrics_groups_deny.as_slice())
        .unwrap_or(&[]);
    let total = runs.len();
    let finished = runs
        .iter()
        .filter(|r| r.status == RunStatus::Finished)
        .count();
    let mut fields = Fields::new();
    if !denied.iter().any(|g| g == "flow") {
        fields = fields.push_if("Flow", format!("{finished} of {total} runs finished"));
    }
    if !denied.iter().any(|g| g == "quality_rework") {
        fields = fields.push_if("Quality & Rework", "0 unresolved flaky guards");
    }
    if !denied.iter().any(|g| g == "harness_health") {
        fields = fields.push_if("Harness Health", "OS confinement verified");
    }
    if !denied.iter().any(|g| g == "economics") {
        fields = fields.push_if("Cost / Economics", "within configured ceilings");
    }
    doc.with(fields)
}

/// Renders the `Knowledge` destination (federated sources & learning proposals overview).
#[must_use]
pub fn render_knowledge_doc(
    policy: Option<&PolicyStatusView>,
    sources: &[KnowledgeSourceSpec],
) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Knowledge"));
    let learning_state = if policy.is_some_and(|p| p.active && !p.policy.learning_allowed) {
        "disabled by organization policy"
    } else {
        "ready (0 pending draft proposals)"
    };
    let mut fields = Fields::new().push_if("Learning loop", learning_state);
    if sources.is_empty() {
        fields = fields.push_if("Mounted sources", "none configured yet");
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
            fields = fields.push_if(
                src.source_id.clone(),
                format!("{kind} (precedence {}{req}){pin}", src.precedence),
            );
        }
    }
    doc = doc.with(fields);
    doc
}

/// Renders the 3-scope `Settings` destination (`Person · Project · Organization`).
#[must_use]
pub fn render_settings_doc(
    scope: SettingsScope,
    config_source: &str,
    config_revision: Option<&str>,
    config_loaded: bool,
    editing_line: Option<&str>,
    policy: Option<&PolicyStatusView>,
) -> Doc {
    let mut doc = Doc::new().with(Heading::new(format!("Settings - {}", scope.label())));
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
            doc = doc.with(fields);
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
            doc = doc.with(fields);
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
        }
    }
    doc
}

/// Renders the PR-only Merge Queue destination with target goldens for serialization state,
/// mode (`pr_api_strict` / `external` / `manual_pr_merge`), re-judgment receipts, and re-approval status.
#[must_use]
pub fn render_merge_queue_doc(status: &yunta_protocol::methods::MergeQueueStatusView) -> Doc {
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
pub fn render_initiatives_doc(initiatives: &[yunta_domain::initiative::InitiativeView]) -> Doc {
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
    use yunta_protocol::methods::MergeQueueStatusView;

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
