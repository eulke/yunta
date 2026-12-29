//! Multi-repository `Initiative` DAG model, static acyclicity & output-reference
//! checking, transitive `skip` propagation, and abort compensation planning.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Upstream stage completion trigger required before downstream stages launch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StageWaitFor {
    #[default]
    Merged,
    PrOpened,
}

/// Behavior when an upstream stage completes with `no_changes`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamNoChangesPolicy {
    #[default]
    Skip,
    Fail,
    Continue,
}

/// The visit of a stage that never ran: visits count from one, as the ones of a step do.
pub const FIRST_STAGE_VISIT: u32 = 1;

fn first_stage_visit() -> u32 {
    FIRST_STAGE_VISIT
}

/// One stage inside a multi-repository [`InitiativeSpec`].
///
/// A stage either runs `workflow` directly in `project_id`, or invokes a published
/// cross-workspace `operation` on behalf of the consumer `project_id` without naming
/// the owner's private repository or workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeStageSpec {
    pub id: String,
    pub project_id: String,
    #[serde(default)]
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(default)]
    pub wait_for: StageWaitFor,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub on_upstream_no_changes: UpstreamNoChangesPolicy,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
}

/// Declarative multi-repository initiative DAG manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeSpec {
    pub id: String,
    #[serde(default)]
    pub description: String,
    pub stages: Vec<InitiativeStageSpec>,
}

/// Overall lifecycle state of an initiative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InitiativeState {
    Defined,
    Running,
    Paused,
    Completed,
    Aborted,
    Failed,
}

/// Runtime state of one stage within an initiative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InitiativeStageStatus {
    Pending,
    Running,
    Succeeded,
    NoChanges,
    Skipped,
    Failed,
    MergedNeedsCompensation,
}

/// Runtime snapshot of one stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeStageRuntime {
    pub id: String,
    pub project_id: String,
    #[serde(default)]
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    pub status: InitiativeStageStatus,
    // It names the run of the stage, so a stage that counted from one again would find the run of
    // its first visit. An older initiative has it under another name.
    #[serde(default = "first_stage_visit", alias = "attempt")]
    pub visit: u32,
    #[serde(default)]
    pub run_id: Option<String>,
    /// Safe work-item identifier linking a published operation handoff without exposing owner runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// Safe lifecycle status of a published operation stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_status: Option<crate::workspaces::WorkStatus>,
    #[serde(default)]
    pub pr_url: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub merge_sha: Option<String>,
    /// Declared safe outputs exported by a completed operation stage.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
    /// Audience-safe failure or decline detail when this stage fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

/// Durable runtime view of a multi-repository initiative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeView {
    pub id: String,
    pub description: String,
    pub state: InitiativeState,
    pub stages: Vec<InitiativeStageRuntime>,
    pub updated_at_ms: i64,
}

/// Static validation of an [`InitiativeSpec`] (`yunta initiative check`).
///
/// Verifies:
/// 1. Non-empty unique stage IDs and non-empty `(project_id, workflow)`.
/// 2. Every `after` reference names an existing stage and the DAG is acyclic.
/// 3. `${stages.<id>.merge_sha}` is ONLY referenced when stage `<id>` declares
///    `wait_for: merged` (`pr_opened` exposes only `pr_url` and `head_sha`).
pub fn check_initiative_spec(spec: &InitiativeSpec) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if spec.id.trim().is_empty() {
        errors.push("initiative `id` must be non-empty".to_string());
    }
    if spec.stages.is_empty() {
        errors.push("initiative must declare at least one stage".to_string());
        return Err(errors);
    }

    let mut by_id: BTreeMap<&str, &InitiativeStageSpec> = BTreeMap::new();
    for s in &spec.stages {
        if s.id.trim().is_empty() {
            errors.push("stage `id` must be non-empty".to_string());
        } else if by_id.insert(s.id.as_str(), s).is_some() {
            errors.push(format!("duplicate stage id `{}`", s.id));
        }
        if s.project_id.trim().is_empty() {
            errors.push(format!(
                "stage `{}` must specify non-empty `project_id`",
                s.id
            ));
        }
        match s.operation.as_deref() {
            Some(op) => {
                if op.trim().is_empty() {
                    errors.push(format!(
                        "stage `{}` must specify a non-empty `operation` name",
                        s.id
                    ));
                }
                if !s.workflow.trim().is_empty() {
                    errors.push(format!(
                        "operation stage `{}` must not specify `workflow`",
                        s.id
                    ));
                }
            }
            None => {
                if s.workflow.trim().is_empty() {
                    errors.push(format!(
                        "stage `{}` must specify non-empty `workflow` or `operation`",
                        s.id
                    ));
                }
            }
        }
    }

    for s in &spec.stages {
        for dep in &s.after {
            if !by_id.contains_key(dep.as_str()) {
                errors.push(format!(
                    "stage `{}` depends on unknown upstream stage `{dep}`",
                    s.id
                ));
            }
        }
        for val in s.inputs.values() {
            for (ref_stage, ref_field) in extract_stage_refs(val) {
                match by_id.get(ref_stage.as_str()) {
                    None => errors.push(format!(
                        "stage `{}` input references unknown stage `{ref_stage}`",
                        s.id
                    )),
                    Some(upstream) => {
                        if upstream.operation.is_some() {
                            match ref_field.strip_prefix("outputs.") {
                                Some(out_key) if crate::id::OutputName::parse(out_key).is_ok() => {
                                    if !depends_transitively(&by_id, s.id.as_str(), ref_stage.as_str())
                                    {
                                        errors.push(format!(
                                            "stage `{}` references operation stage `{ref_stage}` output `{out_key}` without depending on `{ref_stage}` in `after`",
                                            s.id
                                        ));
                                    }
                                }
                                _ => errors.push(format!(
                                    "stage `{}` references unsupported field `{ref_field}` on operation stage `{ref_stage}` (use `${{stages.{ref_stage}.outputs.<name>}}`)",
                                    s.id
                                )),
                            }
                        } else {
                            if ref_field == "merge_sha" && upstream.wait_for != StageWaitFor::Merged
                            {
                                errors.push(format!(
                                    "stage `{}` references `${{stages.{ref_stage}.merge_sha}}`, but upstream `{ref_stage}` has `wait_for: pr_opened` (only `pr_url` and `head_sha` are exposed)",
                                    s.id
                                ));
                            }
                            if !matches!(ref_field.as_str(), "merge_sha" | "pr_url" | "head_sha") {
                                errors.push(format!(
                                    "stage `{}` references unsupported field `{ref_field}` on stage `{ref_stage}`",
                                    s.id
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // Cycle check via Kahn topological sort.
    let mut in_degree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for s in &spec.stages {
        in_degree.insert(s.id.as_str(), 0);
    }
    for s in &spec.stages {
        for dep in &s.after {
            if by_id.contains_key(dep.as_str()) {
                if let Some(deg) = in_degree.get_mut(s.id.as_str()) {
                    *deg += 1;
                }
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(s.id.as_str());
            }
        }
    }
    let mut ready: Vec<&str> = in_degree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut visited = 0usize;
    while let Some(node) = ready.pop() {
        visited += 1;
        if let Some(children) = dependents.get(node) {
            for &child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push(child);
                    }
                }
            }
        }
    }
    if visited < by_id.len() {
        errors.push("initiative stage DAG contains a dependency cycle".to_string());
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Initializes a fresh runtime [`InitiativeView`] from a checked [`InitiativeSpec`].
pub fn initial_initiative_view(spec: &InitiativeSpec, now_ms: i64) -> InitiativeView {
    InitiativeView {
        id: spec.id.clone(),
        description: spec.description.clone(),
        state: InitiativeState::Defined,
        stages: spec
            .stages
            .iter()
            .map(|s| InitiativeStageRuntime {
                id: s.id.clone(),
                project_id: s.project_id.clone(),
                workflow: s.workflow.clone(),
                operation: s.operation.clone(),
                status: InitiativeStageStatus::Pending,
                visit: FIRST_STAGE_VISIT,
                run_id: None,
                work_item_id: None,
                operation_status: None,
                pr_url: None,
                head_sha: None,
                merge_sha: None,
                outputs: BTreeMap::new(),
                failure_reason: None,
            })
            .collect(),
        updated_at_ms: now_ms,
    }
}

/// Returns IDs of stages whose upstream dependencies are satisfied and ready to start.
pub fn ready_stage_ids(spec: &InitiativeSpec, view: &InitiativeView) -> Vec<String> {
    let status_map: BTreeMap<&str, InitiativeStageStatus> = view
        .stages
        .iter()
        .map(|s| (s.id.as_str(), s.status))
        .collect();
    let mut ready = Vec::new();
    for s in &spec.stages {
        if status_map.get(s.id.as_str()) != Some(&InitiativeStageStatus::Pending) {
            continue;
        }
        let deps_ok = s.after.iter().all(|dep| {
            matches!(
                status_map.get(dep.as_str()),
                Some(InitiativeStageStatus::Succeeded) | Some(InitiativeStageStatus::NoChanges)
            )
        });
        if deps_ok {
            ready.push(s.id.clone());
        }
    }
    ready
}

/// Resolves `${stages.<id>.(merge_sha|pr_url|head_sha)}` placeholders in stage inputs.
pub fn render_stage_inputs(
    stage: &InitiativeStageSpec,
    view: &InitiativeView,
) -> Result<BTreeMap<String, String>, String> {
    let by_id: BTreeMap<&str, &InitiativeStageRuntime> =
        view.stages.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut resolved = BTreeMap::new();
    for (k, raw) in &stage.inputs {
        let mut out = raw.clone();
        for (ref_stage, ref_field) in extract_stage_refs(raw) {
            let rt = by_id
                .get(ref_stage.as_str())
                .ok_or_else(|| format!("missing upstream stage `{ref_stage}`"))?;
            let val = if let Some(out_key) = ref_field.strip_prefix("outputs.") {
                rt.outputs.get(out_key).map(String::as_str)
            } else if rt.operation.is_some() {
                None
            } else {
                match ref_field.as_str() {
                    "merge_sha" => rt.merge_sha.as_deref(),
                    "pr_url" => rt.pr_url.as_deref(),
                    "head_sha" => rt.head_sha.as_deref(),
                    _ => None,
                }
            }
            .ok_or_else(|| {
                format!("upstream stage `{ref_stage}` has not produced `{ref_field}`")
            })?;
            out = out.replace(&format!("${{stages.{ref_stage}.{ref_field}}}"), val);
        }
        resolved.insert(k.clone(), out);
    }
    Ok(resolved)
}

/// Applies transitive `skip` (or `fail`) propagation after an upstream stage finishes
/// with `NoChanges` or `Skipped`, never evaluating `${stages.<skipped>.*}`.
pub fn propagate_no_changes_and_skips(spec: &InitiativeSpec, view: &mut InitiativeView) {
    let mut changed = true;
    while changed {
        changed = false;
        let snapshot: BTreeMap<String, InitiativeStageStatus> = view
            .stages
            .iter()
            .map(|s| (s.id.clone(), s.status))
            .collect();
        for s in &spec.stages {
            if snapshot.get(&s.id) != Some(&InitiativeStageStatus::Pending) {
                continue;
            }
            let any_skipped = s
                .after
                .iter()
                .any(|d| snapshot.get(d) == Some(&InitiativeStageStatus::Skipped));
            let any_no_changes = s
                .after
                .iter()
                .any(|d| snapshot.get(d) == Some(&InitiativeStageStatus::NoChanges));
            if any_skipped
                || (any_no_changes && s.on_upstream_no_changes == UpstreamNoChangesPolicy::Skip)
            {
                if let Some(rt) = view.stages.iter_mut().find(|r| r.id == s.id) {
                    rt.status = InitiativeStageStatus::Skipped;
                    changed = true;
                }
            } else if any_no_changes && s.on_upstream_no_changes == UpstreamNoChangesPolicy::Fail {
                if let Some(rt) = view.stages.iter_mut().find(|r| r.id == s.id) {
                    rt.status = InitiativeStageStatus::Failed;
                    view.state = InitiativeState::Failed;
                    changed = true;
                }
            }
        }
    }
}

/// Aborts an initiative and marks every already-merged stage as
/// [`InitiativeStageStatus::MergedNeedsCompensation`], returning `(stage_id, merge_sha)` pairs
/// for bounded revert runs.
pub fn abort_with_compensation(view: &mut InitiativeView, now_ms: i64) -> Vec<(String, String)> {
    view.state = InitiativeState::Aborted;
    view.updated_at_ms = now_ms;
    let mut to_revert = Vec::new();
    for stage in &mut view.stages {
        if let Some(ref sha) = stage.merge_sha {
            if stage.status == InitiativeStageStatus::Succeeded {
                stage.status = InitiativeStageStatus::MergedNeedsCompensation;
                to_revert.push((stage.id.clone(), sha.clone()));
            }
        }
    }
    to_revert
}

/// Extracts unique `(stage_id, field)` placeholders of the form `${stages.<id>.<field>}`.
#[must_use]
pub fn extract_stage_refs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut rest = text;
    while let Some(idx) = rest.find("${stages.") {
        rest = rest.get(idx + "${stages.".len()..).unwrap_or("");
        let Some(end) = rest.find('}') else { break };
        let inner = rest.get(..end).unwrap_or("");
        rest = rest.get(end + 1..).unwrap_or("");
        if let Some((stage_id, field)) = inner.split_once('.') {
            let pair = (stage_id.to_string(), field.to_string());
            if seen.insert(pair.clone()) {
                out.push(pair);
            }
        }
    }
    out
}

/// Returns whether `text` contains at least one syntactically valid `${stages.<id>.<field>}`
/// reference (using the placeholders accepted by [`check_initiative_spec`]) and no malformed
/// `${stages.` fragments. Not a full DAG or declared-output check; callers still validate
/// upstream stage presence and output declarations against the [`InitiativeSpec`].
#[must_use]
pub fn has_valid_stage_reference_template(text: &str) -> bool {
    let refs = extract_stage_refs(text);
    if refs.is_empty() {
        return false;
    }
    let mut remaining = text.to_owned();
    for (stage_id, field) in &refs {
        let valid_stage = !stage_id.trim().is_empty() && !stage_id.contains(char::is_whitespace);
        let valid_field = matches!(field.as_str(), "merge_sha" | "pr_url" | "head_sha")
            || field
                .strip_prefix("outputs.")
                .is_some_and(|out| crate::id::OutputName::parse(out).is_ok());
        if !valid_stage || !valid_field {
            return false;
        }
        remaining = remaining.replace(&format!("${{stages.{stage_id}.{field}}}"), "");
    }
    !remaining.contains("${stages.")
}

fn depends_transitively(
    by_id: &BTreeMap<&str, &InitiativeStageSpec>,
    stage_id: &str,
    target_ancestor: &str,
) -> bool {
    let mut stack: Vec<&str> = by_id
        .get(stage_id)
        .map(|s| s.after.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let mut visited = BTreeSet::new();
    while let Some(cur) = stack.pop() {
        if cur == target_ancestor {
            return true;
        }
        if visited.insert(cur) {
            if let Some(node) = by_id.get(cur) {
                stack.extend(node.after.iter().map(String::as_str));
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_check_rejects_cycles_and_merge_sha_on_pr_opened_stage() {
        let cyclic = InitiativeSpec {
            id: "cyc".into(),
            description: "cycle".into(),
            stages: vec![
                InitiativeStageSpec {
                    id: "a".into(),
                    project_id: "acme/a".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: vec!["b".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::new(),
                },
                InitiativeStageSpec {
                    id: "b".into(),
                    project_id: "acme/b".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: vec!["a".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::new(),
                },
            ],
        };
        assert!(check_initiative_spec(&cyclic).is_err());

        let mut bad_inputs = BTreeMap::new();
        bad_inputs.insert("request".into(), "Adopt ${stages.proto.merge_sha}".into());
        let bad_ref = InitiativeSpec {
            id: "bad-ref".into(),
            description: "bad".into(),
            stages: vec![
                InitiativeStageSpec {
                    id: "proto".into(),
                    project_id: "acme/proto".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::PrOpened,
                    after: Vec::new(),
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::new(),
                },
                InitiativeStageSpec {
                    id: "api".into(),
                    project_id: "acme/api".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: vec!["proto".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: bad_inputs,
                },
            ],
        };
        assert!(check_initiative_spec(&bad_ref).is_err());
    }

    #[test]
    fn transitive_skip_propagation_and_abort_compensation_work() {
        let spec = InitiativeSpec {
            id: "rollout".into(),
            description: "3-stage".into(),
            stages: vec![
                InitiativeStageSpec {
                    id: "s1".into(),
                    project_id: "acme/p1".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: Vec::new(),
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::new(),
                },
                InitiativeStageSpec {
                    id: "s2".into(),
                    project_id: "acme/p2".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: vec!["s1".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::new(),
                },
                InitiativeStageSpec {
                    id: "s3".into(),
                    project_id: "acme/p3".into(),
                    workflow: "fragua".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: vec!["s2".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::new(),
                },
            ],
        };
        assert!(check_initiative_spec(&spec).is_ok());

        // Transitive skip from s1 NoChanges -> s2 Skipped -> s3 Skipped.
        let mut view_skip = initial_initiative_view(&spec, 1000);
        view_skip.stages[0].status = InitiativeStageStatus::NoChanges;
        propagate_no_changes_and_skips(&spec, &mut view_skip);
        assert_eq!(view_skip.stages[1].status, InitiativeStageStatus::Skipped);
        assert_eq!(view_skip.stages[2].status, InitiativeStageStatus::Skipped);

        // Abort after s1 merged marks s1 as MergedNeedsCompensation.
        let mut view_abort = initial_initiative_view(&spec, 2000);
        view_abort.stages[0].status = InitiativeStageStatus::Succeeded;
        view_abort.stages[0].merge_sha = Some("merge-sha-1".into());
        let reverts = abort_with_compensation(&mut view_abort, 3000);
        assert_eq!(reverts, vec![("s1".into(), "merge-sha-1".into())]);
        assert_eq!(
            view_abort.stages[0].status,
            InitiativeStageStatus::MergedNeedsCompensation
        );
    }

    #[test]
    fn operation_stage_validates_outputs_and_blocks_private_git_fields() {
        let mut downstream_inputs = BTreeMap::new();
        downstream_inputs.insert(
            "request".into(),
            "Ship ledger ref ${stages.pay.outputs.ledger-ref}".into(),
        );
        let valid = InitiativeSpec {
            id: "op-rollout".into(),
            description: "Coordinate private operation".into(),
            stages: vec![
                InitiativeStageSpec {
                    id: "pay".into(),
                    project_id: "shop".into(),
                    workflow: String::new(),
                    operation: Some("reconcile".into()),
                    wait_for: StageWaitFor::Merged,
                    after: Vec::new(),
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::from([("order-id".into(), "42".into())]),
                },
                InitiativeStageSpec {
                    id: "ship".into(),
                    project_id: "shop".into(),
                    workflow: "review".into(),
                    operation: None,
                    wait_for: StageWaitFor::PrOpened,
                    after: vec!["pay".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Continue,
                    inputs: downstream_inputs,
                },
            ],
        };
        assert!(check_initiative_spec(&valid).is_ok());

        let mut view = initial_initiative_view(&valid, 1000);
        view.stages[0].status = InitiativeStageStatus::Succeeded;
        view.stages[0]
            .outputs
            .insert("ledger-ref".into(), "LEDGER-42".into());
        let rendered = render_stage_inputs(&valid.stages[1], &view).unwrap();
        assert_eq!(rendered["request"], "Ship ledger ref LEDGER-42");

        // Referencing private merge_sha on an operation stage is rejected.
        let mut bad = valid.clone();
        bad.stages[1]
            .inputs
            .insert("request".into(), "Leak ${stages.pay.merge_sha}".into());
        assert!(check_initiative_spec(&bad).is_err());

        // Specifying both workflow and operation on one stage is rejected.
        let mut both = valid;
        both.stages[0].workflow = "secret".into();
        assert!(check_initiative_spec(&both).is_err());
    }
}
