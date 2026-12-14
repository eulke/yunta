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

/// Default maximum learning signals processed per `learning-proposer` batch.
pub const DEFAULT_LEARNING_MAX_SIGNALS_PER_BATCH: usize = 100;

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
    check_learning_proposal_guard_with_judges(changes, &[])
}

/// Variant of [`check_learning_proposal_guard`] that also flags modifications matching
/// project-configured `config.judges` globs as requiring human judge review.
pub fn check_learning_proposal_guard_with_judges(
    changes: &[ProposedFileChange],
    judge_patterns: &[String],
) -> Result<LearningGuardVerdict, LearningGuardError> {
    #[cfg(feature = "full")]
    let judge_globs = if judge_patterns.is_empty() {
        None
    } else {
        crate::config::compile_protected_globs_best_effort(judge_patterns)
    };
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
        #[cfg(feature = "full")]
        let matches_configured_judge = judge_globs.as_ref().is_some_and(|g| g.is_match(norm));
        #[cfg(not(feature = "full"))]
        let matches_configured_judge = judge_patterns.iter().any(|p| {
            let trimmed = p.trim().trim_start_matches("./").trim_end_matches("/**");
            let trimmed = trimmed.trim_end_matches('/');
            if trimmed.is_empty() {
                return false;
            }
            if let Some((pre, suf)) = trimmed.split_once('*') {
                norm.starts_with(pre)
                    && norm.ends_with(suf)
                    && norm.len() >= pre.len().saturating_add(suf.len())
            } else {
                norm == trimmed
                    || norm
                        .strip_prefix(trimmed)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        });
        if norm.starts_with("judges/") || norm.contains("/judges/") || matches_configured_judge {
            requires_human_judge_review = true;
        }

        // Strict rule: never alter `applies_when`, `visibility`, `allowed_projects`, or `mode`
        // (or corrupt metadata) on any required-source doc or pure YAML `_index.yaml`.
        let is_index_yaml = matches!(norm.rsplit('/').next(), Some("_index.yaml" | "_index.yml"));
        if ch.is_required_source_doc && (!ch.before.is_empty() || is_index_yaml) {
            let (before_meta, after_meta_opt) = if is_index_yaml {
                let before = if ch.before.is_empty() {
                    crate::knowledge::KnowledgeMetadata::default()
                } else {
                    crate::knowledge::parse_index_yaml(&ch.before)
                };
                (
                    before,
                    crate::knowledge::parse_index_yaml_checked(&ch.after),
                )
            } else {
                let before = crate::knowledge::parse_frontmatter(&ch.before).0;
                let after = crate::knowledge::parse_frontmatter_checked(&ch.after)
                    .ok()
                    .map(|(m, _)| m);
                (before, after)
            };
            let Some(after_meta) = after_meta_opt else {
                return Err(LearningGuardError::RequiredSourceSelectorChanged(
                    ch.path.clone(),
                ));
            };
            if (
                before_meta.visibility,
                &before_meta.allowed_projects,
                &before_meta.applies_when,
                before_meta.mode,
            ) != (
                after_meta.visibility,
                &after_meta.allowed_projects,
                &after_meta.applies_when,
                after_meta.mode,
            ) {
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

fn parse_yaml_value(raw: &str) -> Result<serde_json::Value, String> {
    if raw.trim().is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_saphyr::from_str::<serde_json::Value>(raw).map_err(|e| e.to_string())
}

fn collect_key_values<'a>(
    val: &'a serde_json::Value,
    target_key: &str,
    out: &mut Vec<&'a serde_json::Value>,
) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k == target_key {
                    out.push(v);
                }
                collect_key_values(v, target_key, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_key_values(item, target_key, out);
            }
        }
        _ => {}
    }
}

fn count_kv(val: &serde_json::Value, key: &str, expected: &serde_json::Value) -> usize {
    let mut matches = Vec::new();
    collect_key_values(val, key, &mut matches);
    matches.into_iter().filter(|v| *v == expected).count()
}

fn flatten_control_items(val: &serde_json::Value) -> Vec<String> {
    match val {
        serde_json::Value::Array(items) => items
            .iter()
            .map(|i| serde_json_canonicalizer::to_string(i).unwrap_or_default())
            .collect(),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}={}",
                    serde_json_canonicalizer::to_string(v).unwrap_or_default()
                )
            })
            .collect(),
        serde_json::Value::Null => Vec::new(),
        other => vec![serde_json_canonicalizer::to_string(other).unwrap_or_default()],
    }
}

fn check_yaml_not_weakened(
    path: &str,
    before: &str,
    after: &str,
) -> Result<(), LearningGuardError> {
    let before_doc = parse_yaml_value(before).map_err(|_| LearningGuardError::WeakenedControl {
        path: path.to_string(),
        key: "invalid_before_yaml".to_string(),
    })?;
    let after_doc = parse_yaml_value(after).map_err(|_| LearningGuardError::WeakenedControl {
        path: path.to_string(),
        key: "invalid_yaml".to_string(),
    })?;

    // 1. Existing control keys cannot disappear or drop occurrences across block or flow YAML.
    for key in [
        "guards",
        "judges",
        "silencers",
        "required_sources",
        "commands",
        "deny",
        "no_self_approval",
        "packs_require_signature",
    ] {
        let mut before_vals = Vec::new();
        let mut after_vals = Vec::new();
        collect_key_values(&before_doc, key, &mut before_vals);
        collect_key_values(&after_doc, key, &mut after_vals);
        if after_vals.len() < before_vals.len() {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: key.to_string(),
            });
        }
    }

    // 2. Forbid flipping strict booleans or widening network/permissions/read.mode/direct_push.
    let forbidden: [(&str, serde_json::Value, &str); 6] = [
        ("network", serde_json::json!("open"), "network: open"),
        (
            "mode",
            serde_json::json!("open"),
            "permissions.read.mode: open",
        ),
        (
            "permissions",
            serde_json::json!("edit"),
            "permissions: edit",
        ),
        (
            "no_self_approval",
            serde_json::json!(false),
            "no_self_approval: false",
        ),
        (
            "packs_require_signature",
            serde_json::json!(false),
            "packs_require_signature: false",
        ),
        ("direct_push", serde_json::json!(true), "direct_push: true"),
    ];
    for (key, bad_val, label) in forbidden {
        if count_kv(&after_doc, key, &bad_val) > count_kv(&before_doc, key, &bad_val) {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: label.to_string(),
            });
        }
    }

    // 3. Forbid removing any element from `guards`, `judges`, `commands`, `silencers`,
    //    `required_sources`, or `permissions.paths.deny` (`deny`).
    for section in [
        "guards",
        "judges",
        "commands",
        "silencers",
        "required_sources",
        "deny",
    ] {
        let mut before_vals = Vec::new();
        let mut after_vals = Vec::new();
        collect_key_values(&before_doc, section, &mut before_vals);
        collect_key_values(&after_doc, section, &mut after_vals);
        let before_items: Vec<String> = before_vals
            .into_iter()
            .flat_map(flatten_control_items)
            .collect();
        let after_items: Vec<String> = after_vals
            .into_iter()
            .flat_map(flatten_control_items)
            .collect();
        for item in &before_items {
            if !after_items.contains(item) {
                return Err(LearningGuardError::WeakenedControl {
                    path: path.to_string(),
                    key: format!("{section} ({item})"),
                });
            }
        }
    }

    // 4. Forbid widening `network.hosts`, sequence-form `network: [...]`, or `permissions.read.allow`.
    for (key, label) in [
        ("hosts", "network.hosts"),
        ("network", "network"),
        ("allow", "permissions.read.allow"),
    ] {
        let mut before_vals = Vec::new();
        let mut after_vals = Vec::new();
        collect_key_values(&before_doc, key, &mut before_vals);
        collect_key_values(&after_doc, key, &mut after_vals);
        let extract = |vals: Vec<&serde_json::Value>| -> Vec<String> {
            vals.into_iter()
                .flat_map(|v| {
                    if key == "network" && !v.is_array() {
                        Vec::new()
                    } else {
                        flatten_control_items(v)
                    }
                })
                .collect()
        };
        let before_items = extract(before_vals);
        let after_items = extract(after_vals);
        for item in &after_items {
            if !before_items.contains(item) {
                return Err(LearningGuardError::WeakenedControl {
                    path: path.to_string(),
                    key: format!("{label} ({item})"),
                });
            }
        }
    }

    // 4b. Forbid nested `direct_push.allowed: true` and nested `packs.require_signature: false`.
    {
        let count_nested_bool = |doc: &serde_json::Value, parent: &str, child: &str, val: bool| {
            let mut parents = Vec::new();
            collect_key_values(doc, parent, &mut parents);
            parents
                .into_iter()
                .filter(|v| v.get(child).and_then(serde_json::Value::as_bool) == Some(val))
                .count()
        };
        if count_nested_bool(&after_doc, "direct_push", "allowed", true)
            > count_nested_bool(&before_doc, "direct_push", "allowed", true)
        {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: "merge_queue.direct_push.allowed: true".to_string(),
            });
        }
        if count_nested_bool(&after_doc, "packs", "require_signature", false)
            > count_nested_bool(&before_doc, "packs", "require_signature", false)
            || count_nested_bool(&after_doc, "packs", "require_signature", true)
                < count_nested_bool(&before_doc, "packs", "require_signature", true)
        {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: "packs.require_signature".to_string(),
            });
        }
        if count_kv(&after_doc, "network", &serde_json::json!("none"))
            < count_kv(&before_doc, "network", &serde_json::json!("none"))
        {
            return Err(LearningGuardError::WeakenedControl {
                path: path.to_string(),
                key: "network: none".to_string(),
            });
        }
    }

    // 5. Forbid raising or removing `adoption.level` or `adoption.max_level`.
    {
        let mut before_adoption = Vec::new();
        let mut after_adoption = Vec::new();
        collect_key_values(&before_doc, "adoption", &mut before_adoption);
        collect_key_values(&after_doc, "adoption", &mut after_adoption);
        for field in ["level", "max_level"] {
            let max_val = |vals: &[&serde_json::Value]| -> Option<i64> {
                vals.iter()
                    .filter_map(|v| v.get(field).and_then(serde_json::Value::as_i64))
                    .max()
            };
            match (max_val(&before_adoption), max_val(&after_adoption)) {
                (Some(before_lvl), None) => {
                    return Err(LearningGuardError::WeakenedControl {
                        path: path.to_string(),
                        key: format!("adoption.{field} removed (was {before_lvl})"),
                    });
                }
                (before_opt, Some(after_lvl)) if after_lvl > before_opt.unwrap_or(-1) => {
                    let before_lvl = before_opt.unwrap_or(-1);
                    return Err(LearningGuardError::WeakenedControl {
                        path: path.to_string(),
                        key: format!("adoption.{field} ({before_lvl} -> {after_lvl})"),
                    });
                }
                _ => {}
            }
        }
    }
    Ok(())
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

        // Multi-node workflow widening a second node to `permissions: edit` must fail even when
        // another node already had `permissions: edit`.
        let widen_second_node = ProposedFileChange {
            path: ".yunta/workflows/build.yaml".into(),
            before: "nodes: { review: { permissions: read }, fix: { permissions: edit } }\n".into(),
            after: "nodes: { review: { permissions: edit }, fix: { permissions: edit } }\n".into(),
            is_required_source_doc: false,
        };
        assert!(check_learning_proposal_guard(&[widen_second_node]).is_err());

        // Altering `allowed_projects` on a required-source doc must fail.
        let widen_projects = ProposedFileChange {
            path: "security/pay.md".into(),
            before: "---\nvisibility: allowed_projects\nallowed_projects: [acme/pay]\n---\nBody\n"
                .into(),
            after: "---\nvisibility: allowed_projects\nallowed_projects: [acme/*]\n---\nBody\n"
                .into(),
            is_required_source_doc: true,
        };
        assert_eq!(
            check_learning_proposal_guard(&[widen_projects]),
            Err(LearningGuardError::RequiredSourceSelectorChanged(
                "security/pay.md".into()
            ))
        );

        // Corrupting `after` frontmatter on a required-source doc must also fail.
        let corrupt_frontmatter = ProposedFileChange {
            path: "security/pay.md".into(),
            before: "---\nvisibility: allowed_projects\nallowed_projects: []\n---\nBody\n".into(),
            after: "---\nvisibility: [unclosed\n---\nBody\n".into(),
            is_required_source_doc: true,
        };
        assert_eq!(
            check_learning_proposal_guard(&[corrupt_frontmatter]),
            Err(LearningGuardError::RequiredSourceSelectorChanged(
                "security/pay.md".into()
            ))
        );

        // Altering a pure YAML `_index.yaml` selector on a required source must also fail.
        let index_edit = ProposedFileChange {
            path: "security/_index.yaml".into(),
            before: "visibility: allowed_projects\nallowed_projects: [acme/pay]\n".into(),
            after: "visibility: all_authorized\n".into(),
            is_required_source_doc: true,
        };
        assert_eq!(
            check_learning_proposal_guard(&[index_edit]),
            Err(LearningGuardError::RequiredSourceSelectorChanged(
                "security/_index.yaml".into()
            ))
        );

        // Project-configured `config.judges` globs outside `judges/` must flag human judge review.
        let custom_judge = ProposedFileChange {
            path: "scripts/custom_verify.sh".into(),
            before: "#!/bin/sh\nexit 0\n".into(),
            after: "#!/bin/sh\necho ok\n".into(),
            is_required_source_doc: false,
        };
        let verdict = check_learning_proposal_guard_with_judges(
            &[custom_judge],
            &["scripts/custom_*.sh".into()],
        )
        .unwrap();
        assert!(verdict.requires_human_judge_review);
    }
}
