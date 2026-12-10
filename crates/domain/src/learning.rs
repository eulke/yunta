//! Continuous learning loop domain model: structured `learning_events` signals,
//! deterministic statistical pre-clustering, bounded proposal metadata, rejection
//! cooldowns, and strict anti-weakening proposal guards (`wasm32`-ready).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default minimum runs in a cluster before invoking `learning-proposer`.
pub const DEFAULT_LEARNING_MIN_CLUSTER_RUNS: usize = 3;

/// Default minimum incidence percentage (`15%`) before invoking `learning-proposer`.
pub const DEFAULT_LEARNING_MIN_INCIDENCE_PCT: u32 = 15;

/// Default rejection cooldown duration in milliseconds (14 days).
pub const DEFAULT_LEARNING_REJECT_COOLDOWN_MS: i64 = 14 * 24 * 60 * 60 * 1_000;

/// Default daily cap on automated `learning-proposer` runs.
pub const DEFAULT_LEARNING_MAX_RUNS_PER_DAY: u32 = 3;

/// Multiplier converting cluster occurrence ratios into whole percentage points.
const PERCENT_SCALE: usize = 100;

/// Kind of structured signal recorded in `learning_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LearningSignalKind {
    RunCompleted,
    PrMergedClean,
    PrMergeRepaired,
    PrHumanRework,
    PrReverted,
}

/// One structured learning signal persisted in `learning_events` (actor ID omitted when privacy ceiling is `none`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningSignal {
    pub signal_seq: u64,
    pub at_ms: i64,
    pub kind: LearningSignalKind,
    pub run_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    pub area: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_pattern: Option<String>,
}

/// Deterministic statistical cluster aggregated over `learning_events` before any LLM synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningCluster {
    pub cluster_key: String,
    pub area: String,
    pub failure_kind: String,
    pub stack: String,
    pub file_pattern: String,
    pub signal_count: usize,
    pub incidence_pct: u32,
    pub sample_runs: Vec<String>,
}

/// Deterministically clusters `signals` by `(failure_kind, stack, area, file_pattern)` and
/// returns clusters meeting `signal_count >= min_runs` or `incidence_pct >= min_incidence_pct`.
#[must_use]
pub fn cluster_learning_signals(
    signals: &[LearningSignal],
    min_runs: usize,
    min_incidence_pct: u32,
) -> Vec<LearningCluster> {
    if signals.is_empty() {
        return Vec::new();
    }
    let total = signals.len();
    let mut grouped: BTreeMap<(String, String, String, String), Vec<&LearningSignal>> =
        BTreeMap::new();
    for sig in signals {
        let fk = sig
            .failure_kind
            .clone()
            .unwrap_or_else(|| "general".to_string());
        let st = sig.stack.clone().unwrap_or_else(|| "default".to_string());
        let fp = sig.file_pattern.clone().unwrap_or_else(|| "*".to_string());
        grouped
            .entry((fk, st, sig.area.clone(), fp))
            .or_default()
            .push(sig);
    }

    let mut out = Vec::new();
    for ((fk, st, area, fp), items) in grouped {
        let count = items.len();
        let pct = u32::try_from(count.saturating_mul(PERCENT_SCALE) / total).unwrap_or(100);
        if count >= min_runs || pct >= min_incidence_pct {
            let mut sample_runs: Vec<String> = items.iter().map(|s| s.run_id.clone()).collect();
            sample_runs.sort();
            sample_runs.dedup();
            sample_runs.truncate(5);
            out.push(LearningCluster {
                cluster_key: format!("{fk}:{st}:{area}:{fp}"),
                area,
                failure_kind: fk,
                stack: st,
                file_pattern: fp,
                signal_count: count,
                incidence_pct: pct,
                sample_runs,
            });
        }
    }
    out.sort_by(|a, b| {
        b.signal_count
            .cmp(&a.signal_count)
            .then_with(|| a.cluster_key.cmp(&b.cluster_key))
    });
    out
}

/// Lifecycle state of one learning proposal Draft PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LearningProposalStatus {
    DraftPrOpen,
    Merged,
    Dismissed,
    EvaluatedEffective,
    EvaluatedConfounded,
    Reverted,
}

/// Persisted Draft PR learning proposal record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningProposal {
    pub proposal_id: String,
    pub cluster_key: String,
    pub target_source_id: String,
    pub target_path: String,
    pub title: String,
    pub summary: String,
    pub status: LearningProposalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until_ms: Option<i64>,
    pub requires_human_judge_review: bool,
    pub created_at_ms: i64,
}

/// Proposed file edit evaluated by the anti-weakening guard before any Draft PR opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProposedFileChange {
    pub path: String,
    pub before: String,
    pub after: String,
    #[serde(default)]
    pub is_required_source_doc: bool,
}

/// Violation detected by the deterministic learning anti-weakening guard.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LearningGuardError {
    #[error("learning proposal cannot modify protected path `{0}`")]
    ForbiddenPath(String),
    #[error("learning proposal cannot remove or weaken `{key}` in `{path}`")]
    WeakenedControl { path: String, key: String },
    #[error("learning proposal cannot alter `applies_when` or `visibility` on required-source doc `{0}`")]
    RequiredSourceSelectorChanged(String),
}

/// Outcome of validating a learning proposal's changes against the anti-weakening guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearningGuardVerdict {
    pub requires_human_judge_review: bool,
}

/// Deterministically verifies that a learning proposal never weakens checks, guards,
/// commands, silencers, policy ceilings, or required-source selectors (`applies_when`/`visibility`).
pub fn check_learning_proposal_guard(
    changes: &[ProposedFileChange],
) -> Result<LearningGuardVerdict, LearningGuardError> {
    let mut requires_human_judge_review = false;
    for ch in changes {
        let norm = ch.path.trim_start_matches("./");
        if norm.starts_with(".git/")
            || norm == ".git"
            || norm.starts_with("spec/")
            || norm.contains("..")
            || norm.starts_with('/')
        {
            return Err(LearningGuardError::ForbiddenPath(ch.path.clone()));
        }
        if norm.starts_with("judges/") || norm.contains("/judges/") {
            requires_human_judge_review = true;
        }

        // Strict rule: never alter `applies_when` or `visibility` on any existing required-source doc.
        if ch.is_required_source_doc && !ch.before.is_empty() {
            let before_sel = extract_selector_lines(&ch.before);
            let after_sel = extract_selector_lines(&ch.after);
            if before_sel != after_sel {
                return Err(LearningGuardError::RequiredSourceSelectorChanged(
                    ch.path.clone(),
                ));
            }
        }

        // Strict rule on config/workflow/policy YAML: never weaken guards, commands, silencers,
        // required_sources, or widen network/permissions/adoption.
        if norm.ends_with(".yaml") || norm.ends_with(".yml") {
            check_yaml_not_weakened(norm, &ch.before, &ch.after)?;
        }
    }
    Ok(LearningGuardVerdict {
        requires_human_judge_review,
    })
}

fn extract_selector_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_applies = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("visibility:") {
            out.push(trimmed.to_string());
            in_applies = false;
        } else if trimmed == "applies_when:" || trimmed.starts_with("applies_when:") {
            out.push(trimmed.to_string());
            in_applies = true;
        } else if in_applies {
            if line.starts_with(' ') || line.starts_with('\t') {
                out.push(trimmed.to_string());
            } else {
                in_applies = false;
            }
        }
    }
    out
}

fn check_yaml_not_weakened(
    path: &str,
    before: &str,
    after: &str,
) -> Result<(), LearningGuardError> {
    // 1. Existing commands.*, guards, silencers, and required_sources lines cannot disappear or shrink.
    for key in [
        "guards:",
        "silencers:",
        "required_sources:",
        "commands:",
        "no_self_approval:",
        "packs_require_signature:",
    ] {
        let before_count = before.lines().filter(|l| l.trim().starts_with(key)).count();
        let after_count = after.lines().filter(|l| l.trim().starts_with(key)).count();
        if after_count < before_count {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: key.trim_end_matches(':').to_string(),
            });
        }
    }

    // 2. Forbid flipping strict booleans to false or widening network/permissions/adoption.
    for forbidden_after in [
        "network: open",
        "permissions: edit",
        "no_self_approval: false",
        "packs_require_signature: false",
        "direct_push: true",
    ] {
        if after.contains(forbidden_after) && !before.contains(forbidden_after) {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: forbidden_after.to_string(),
            });
        }
    }

    // 3. Forbid removing any line under `guards:` or `commands:`.
    let before_guards = extract_section_items(before, "guards:");
    let after_guards = extract_section_items(after, "guards:");
    for item in &before_guards {
        if !after_guards.contains(item) {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: format!("guards ({item})"),
            });
        }
    }
    let before_cmds = extract_section_items(before, "commands:");
    let after_cmds = extract_section_items(after, "commands:");
    for item in &before_cmds {
        if !after_cmds.contains(item) {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: format!("commands ({item})"),
            });
        }
    }
    Ok(())
}

fn extract_section_items(yaml: &str, header: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut active = false;
    let mut header_indent = 0usize;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if trimmed == header {
            active = true;
            header_indent = indent;
            continue;
        }
        if active {
            if indent > header_indent {
                items.push(trimmed.to_string());
            } else {
                active = false;
            }
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_rejects_weakened_guards_and_required_source_selector_edits() {
        let weaken_guard = ProposedFileChange {
            path: ".yunta/config.yaml".into(),
            before: "guards:\n  - cargo test\n  - cargo clippy\n".into(),
            after: "guards:\n  - cargo test\n".into(),
            is_required_source_doc: false,
        };
        assert!(check_learning_proposal_guard(&[weaken_guard]).is_err());

        let weaken_selector = ProposedFileChange {
            path: "security/crypto.md".into(),
            before: "---\nvisibility: all_authorized\napplies_when:\n  stack: [rust]\n---\nBody\n"
                .into(),
            after: "---\nvisibility: allowed_projects\napplies_when:\n  stack: [go]\n---\nBody\n"
                .into(),
            is_required_source_doc: true,
        };
        assert_eq!(
            check_learning_proposal_guard(&[weaken_selector]),
            Err(LearningGuardError::RequiredSourceSelectorChanged(
                "security/crypto.md".into()
            ))
        );

        let valid_rule = ProposedFileChange {
            path: "rules/rust-errors.md".into(),
            before: String::new(),
            after: "# Propagate structured errors\nUse typed ProtocolError values.\n".into(),
            is_required_source_doc: false,
        };
        let verdict = check_learning_proposal_guard(&[valid_rule]).unwrap();
        assert!(!verdict.requires_human_judge_review);
    }
}
