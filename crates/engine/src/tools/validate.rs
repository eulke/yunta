//! Submission validation rules (`tasks`, `spec`, `recommendation`, `findings`,
//! scope, protected paths, silencers, and `patch_submission` patching).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use globset::GlobBuilder;
use regex::Regex;
use serde_json::Value;
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
use yunta_domain::config::{Config, RunConfig};
use yunta_domain::document::{
    split_lines, Passage, RecommendationDocument, SpecDocument, TaskCriterion,
};
use yunta_domain::id::{GateId, OptionId, TaskId};
use yunta_domain::plan::check::{faults, PlanRule};
use yunta_domain::plan::PlanDocument;

/// Result of validating a [`PlanDocument`] statically against plan and policy rules.
#[derive(Debug, Default)]
pub(crate) struct TasksStaticValidation {
    /// Judge files named inside task scopes (triggers person confirmation, never silently allowed).
    pub(crate) touched_judges: Vec<String>,
}

/// Refuses `plan` once with everything it says wrong, one line for each thing: what
/// [`faults`] finds, a reason that comes from a line `tree` does not have and, where agents of this
/// run build the plan, a step somebody else does. The refusal carries the rule of the first line.
pub(crate) fn validate_what_a_plan_says(
    plan: &PlanDocument,
    tree: &Path,
    is_built: bool,
) -> Result<(), ToolRefusal> {
    let own = faults(plan).into_iter();
    let mut wrong: Vec<(RuleId, String)> = own
        .map(|fault| (rule_of(fault.rule), format!("{}: {}", fault.at, fault.says)))
        .collect();
    for (at, from) in plan.why.from.iter().enumerate() {
        if let Some(says) = missing_line(tree, from) {
            wrong.push((RuleId::PlanNames, format!("/why/from/{at}: {says}")));
        }
    }
    if is_built {
        wrong.extend(steps_of_others(plan).map(|says| (RuleId::CriteriaPresent, says)));
    }
    let Some((first, _)) = wrong.first() else {
        return Ok(());
    };
    let rule = *first;
    let lines: Vec<String> = wrong.into_iter().map(|(_, line)| line).collect();
    Err(ToolRefusal {
        why: lines.join("\n"),
        ..refusal(rule, None)
    })
}

/// One line for each step of `plan` that is not for an agent to build. Building around what a
/// person does is not something a `tasks` step can do.
fn steps_of_others(plan: &PlanDocument) -> impl Iterator<Item = String> + '_ {
    plan.steps.iter().enumerate().filter_map(|(at, step)| {
        let who = step.who.as_ref()?;
        Some(format!(
            "/steps/{at}/who: agents of this run build every step of this plan, and {who} does step `{}`: leave the step out and name it in `limits.left_out`, or leave `who` out and say how an agent proves it",
            step.id
        ))
    })
}

const fn rule_of(rule: PlanRule) -> RuleId {
    match rule {
        PlanRule::Says => RuleId::PlanSays,
        PlanRule::Names => RuleId::PlanNames,
        PlanRule::Sums => RuleId::PlanSums,
        PlanRule::Order => RuleId::PlanOrder,
        PlanRule::WayBack => RuleId::PlanWayBack,
        PlanRule::Picture => RuleId::PlanPicture,
    }
}

/// What is wrong with `from` when it names a file of `tree` with a line, as `src/retry.rs:18`, and
/// that line is not there. A ticket, a message or a log somewhere else names no such line.
fn missing_line(tree: &Path, from: &str) -> Option<String> {
    let (path, lines) = from.trim().rsplit_once(':')?;
    let lines = Passage::parse(lines).ok()?;
    let looks_like_a_path = path.contains(['/', '.']) && !path.contains("://");
    if !looks_like_a_path || path.contains(char::is_whitespace) {
        return None;
    }
    let Ok(text) = crate::workflows::read_confined_text_file(tree, path) else {
        return Some(format!("the repository has no file `{path}` to read"));
    };
    let has = split_lines(&text).len();
    let last = usize::try_from(lines.end).unwrap_or(usize::MAX);
    (last > has).then(|| format!("`{path}` has {has} lines and no line {last}"))
}

/// Validates a submitted [`PlanDocument`] against static plan rules:
/// `criteria-present`, `proof-declared`, `unproven-declared`, `depends-acyclic`,
/// `shapes-owned`, `scope-allowed`, `judge-change-declared`, and `plan-against-spec`.
///
/// What a step declares is always checked. What it leaves out is asked for only where `is_built`,
/// because nobody runs the criteria of a plan that no agent of the run builds. It takes the plan as
/// [`validate_what_a_plan_says`] accepts it.
pub(crate) fn validate_tasks_static(
    plan: &PlanDocument,
    raw_value: &Value,
    config: &Config,
    accepted_spec: Option<&SpecDocument>,
    allows_protected_proposal: &[String],
    is_built: bool,
) -> Result<TasksStaticValidation, ToolRefusal> {
    let step_ids: BTreeSet<&TaskId> = plan.steps.iter().map(|step| &step.id).collect();

    // Check `shapes-owned`.
    let mut shape_owners: BTreeMap<String, (TaskId, String)> = BTreeMap::new();
    for shape in &plan.shapes {
        let Some(owner) = plan.step(&shape.owner) else {
            return Err(refusal(
                RuleId::ShapesOwned,
                Some(&format!(
                    "shape `{}` owner `{}` is not a step of this plan",
                    shape.name, shape.owner
                )),
            ));
        };
        let file = plan_file(&shape.file);
        let has_a_scope = is_built || !owner.scope.is_empty();
        if has_a_scope && !path_in_scope_list(&file, &owner.scope) {
            return Err(refusal(
                RuleId::ShapesOwned,
                Some(&format!(
                    "shape `{}` file `{}` is outside owner `{}` scope",
                    shape.name, shape.file, shape.owner
                )),
            ));
        }
        shape_owners.insert(shape.name.clone(), (shape.owner.clone(), file));
    }

    // Build dependency graph (`depends_on` + `uses` -> shape owner) and verify `depends-acyclic`.
    let mut deps: BTreeMap<TaskId, BTreeSet<TaskId>> = BTreeMap::new();
    for task in &plan.steps {
        let mut set = BTreeSet::new();
        for dep in &task.depends_on {
            if dep == &task.id {
                return Err(refusal(
                    RuleId::DependsAcyclic,
                    Some(&format!("step `{}` cannot depend on itself", task.id)),
                ));
            }
            set.insert(dep.clone());
        }
        for used in &task.uses {
            let Some((owner, _)) = shape_owners.get(used) else {
                return Err(refusal(
                    RuleId::ShapesOwned,
                    Some(&format!(
                        "step `{}` uses undeclared shape `{used}`",
                        task.id
                    )),
                ));
            };
            if owner != &task.id {
                set.insert(owner.clone());
            }
        }
        // Only the shape owner may change the shape's file.
        for ch in &task.changes {
            let file = plan_file(&ch.at);
            for (shape_name, (owner, shape_file)) in &shape_owners {
                if file == *shape_file && owner != &task.id {
                    return Err(refusal(
                        RuleId::ShapesOwned,
                        Some(&format!(
                            "step `{}` modifies shape `{shape_name}` file `{shape_file}` owned by `{owner}`",
                            task.id
                        )),
                    ));
                }
            }
        }
        deps.insert(task.id.clone(), set);
    }
    check_deps_acyclic(&deps)?;

    let mut touched_judges = Vec::new();

    // Check raw steps array for explicit `proof` key presence on non-guard cmd/run criteria.
    let raw_steps = raw_value.get("steps").and_then(Value::as_array);

    for (t_idx, task) in plan.steps.iter().enumerate() {
        // `criteria-present`
        if is_built && task.criteria.is_empty() {
            return Err(refusal(
                RuleId::CriteriaPresent,
                Some(&format!("step `{}` declares no criteria", task.id)),
            ));
        }

        // `proof-declared` and `unproven-declared`
        let changes: BTreeSet<_> = task.changes.iter().map(|c| plan_file(&c.at)).collect();
        let mut all_guards = true;
        let raw_criteria = raw_steps
            .and_then(|arr| arr.get(t_idx))
            .and_then(|t| t.get("criteria"))
            .and_then(Value::as_array);
        for (c_idx, crit) in task.criteria.iter().enumerate() {
            match crit {
                TaskCriterion::Cmd { guard, proof, .. }
                | TaskCriterion::Run { guard, proof, .. } => {
                    if !*guard {
                        let overlay = proof.iter().map(|p| plan_file(p)).collect();
                        if !changes.is_empty() && changes.is_subset(&overlay) {
                            return Err(refusal(RuleId::ProofDeclared, Some("Copying every planned change to the base also copies the solution. List only independent proof files or use an empty proof list for a self-contained check.")));
                        }
                        all_guards = false;
                        // Require explicit `proof` key in the submitted JSON (even `proof: []`).
                        let has_proof_key = raw_criteria
                            .and_then(|arr| arr.get(c_idx))
                            .and_then(Value::as_object)
                            .is_some_and(|obj| obj.contains_key("proof"));
                        if !has_proof_key {
                            return Err(refusal(
                                RuleId::ProofDeclared,
                                Some(&format!(
                                    "step `{}` criterion #{} omits required `proof` key (use `proof: []` if self-contained)",
                                    task.id,
                                    c_idx + 1
                                )),
                            ));
                        }
                    }
                }
                TaskCriterion::Gone { .. } => {
                    all_guards = false;
                }
            }
        }
        if is_built && all_guards && task.unproven.as_deref().unwrap_or("").trim().is_empty() {
            return Err(refusal(
                RuleId::UnprovenDeclared,
                Some(&format!(
                    "step `{}` has only guard criteria and omits `unproven` explanation",
                    task.id
                )),
            ));
        }

        // `scope-allowed` and `judge-change-declared`
        for pat in &task.scope {
            let norm = pat.trim().trim_start_matches("./");
            if norm.is_empty() || norm.contains("..") {
                return Err(refusal(
                    RuleId::ScopeAllowed,
                    Some(&format!(
                        "invalid scope entry `{pat}` in step `{}`",
                        task.id
                    )),
                ));
            }
            if is_hard_protected_path(norm)
                || path_matches_pattern_list(norm, &config.run.permissions.org_paths_deny)
            {
                return Err(refusal(
                    RuleId::ScopeAllowed,
                    Some(&format!(
                        "step `{}` scope `{norm}` reaches an unconditionally protected path",
                        task.id
                    )),
                ));
            }
            if path_matches_pattern_list(norm, &config.run.permissions.paths_deny) {
                if !allows_protected_proposal.is_empty()
                    && path_matches_pattern_list(norm, allows_protected_proposal)
                {
                    touched_judges.push(norm.to_string());
                } else {
                    return Err(refusal(
                        RuleId::ScopeAllowed,
                        Some(&format!(
                            "step `{}` scope `{norm}` reaches a protected path",
                            task.id
                        )),
                    ));
                }
            } else if path_matches_pattern_list(norm, &config.run.judges) {
                touched_judges.push(norm.to_string());
            }
        }
    }

    // `plan-against-spec`: revised plan must not contradict an already accepted spec.
    if let Some(spec) = accepted_spec {
        let mut accepted_proof_files: BTreeMap<String, TaskId> = BTreeMap::new();
        for (tid, tspec) in &spec.tasks {
            if !step_ids.contains(tid) {
                return Err(refusal(
                    RuleId::PlanAgainstSpec,
                    Some(&format!(
                        "revised plan dropped step `{tid}` that has accepted spec proofs"
                    )),
                ));
            }
            for file in &tspec.files {
                accepted_proof_files.insert(plan_file(&file.path), tid.clone());
            }
        }
        for task in &plan.steps {
            for ch in &task.changes {
                if let Some(spec_owner) = accepted_proof_files.get(&plan_file(&ch.at)) {
                    return Err(refusal(
                        RuleId::PlanAgainstSpec,
                        Some(&format!(
                            "step `{}` attempts to change accepted spec proof file `{}` (from step `{spec_owner}`)",
                            task.id, ch.at
                        )),
                    ));
                }
            }
        }
    }

    Ok(TasksStaticValidation { touched_judges })
}

/// Validates that every task scope is directionally contained within `workspace.test_paths`
/// under Adoption Level 0 (`repro_only`).
pub(crate) fn validate_adoption_level_0_tasks(
    adoption_level: yunta_domain::ingestion::AdoptionLevel,
    plan: &PlanDocument,
    config: &RunConfig,
) -> Result<(), ToolRefusal> {
    if adoption_level != yunta_domain::ingestion::AdoptionLevel::ReproOnly {
        return Ok(());
    }
    if config.workspace.test_paths.is_empty() {
        return Err(refusal(
            RuleId::ScopeAllowed,
            Some("Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`"),
        ));
    }
    for task in &plan.steps {
        if task.scope.is_empty() {
            return Err(refusal(
                RuleId::ScopeAllowed,
                Some(&format!(
                    "step `{}` must declare explicit scope within `workspace.test_paths` under Adoption Level 0",
                    task.id
                )),
            ));
        }
        for pat in &task.scope {
            let norm = pat.trim().trim_start_matches("./");
            if !scope_pattern_contained_in(norm, &config.workspace.test_paths) {
                return Err(refusal(
                    RuleId::ScopeAllowed,
                    Some(&format!(
                        "step `{}` scope `{norm}` is outside `workspace.test_paths` under Adoption Level 0 (repro_only)",
                        task.id
                    )),
                ));
            }
        }
    }
    Ok(())
}

/// Only the exact approved scope entries follow a task into a session or
/// its engine-written proof files.
pub(crate) fn approved_task_paths(scope: &[String], approved: &BTreeSet<String>) -> Vec<String> {
    scope
        .iter()
        .filter_map(|pattern| {
            approved
                .get(pattern.trim().trim_start_matches("./"))
                .cloned()
        })
        .collect()
}

/// Concrete paths in a plan, including proof sources, share a file identity.
/// Keep invalid inputs intact so an absolute path cannot become a relative grant.
fn plan_file(value: &str) -> String {
    let value = value.trim();
    if !is_safe_tree_relative_path(value) {
        return value.to_owned();
    }
    value
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Immutable contents shared by assignments, independent of the spelling
/// of a relative path. Keep only digests outside the accepted document.
#[derive(Clone, Default)]
pub(crate) struct ProofFiles(BTreeMap<String, yunta_domain::id::Digest>);

impl ProofFiles {
    pub(crate) fn include(
        &mut self,
        spec: &yunta_domain::document::TaskSpec,
    ) -> Result<(), String> {
        for file in &spec.files {
            let path = plan_file(&file.path);
            let digest = yunta_domain::id::Digest::of_bytes(file.content.as_bytes());
            let prior = self.0.entry(path.clone()).or_insert_with(|| digest.clone());
            if prior != &digest {
                return Err(format!(
                    "Conflicting proof contents at `{}`",
                    path.escape_debug()
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A missing, unreadable or redirected proof also loses its identity.
    pub(crate) fn changed(&self, tree: &Path) -> Option<String> {
        self.0.iter().find_map(|(path, expected)| {
            let matches = crate::workflows::read_confined_text_file(tree, path)
                .is_ok_and(|body| yunta_domain::id::Digest::of_bytes(body.as_bytes()) == *expected);
            (!matches).then(|| path.clone())
        })
    }
}

/// Validates that every concrete proof file in a [`SpecDocument`] stays strictly inside
/// `workspace.test_paths` under Adoption Level 0 (`repro_only`) before proof materialization.
pub(crate) fn validate_adoption_level_0_spec(
    adoption_level: yunta_domain::ingestion::AdoptionLevel,
    spec: &SpecDocument,
    config: &RunConfig,
) -> Result<(), ToolRefusal> {
    if adoption_level != yunta_domain::ingestion::AdoptionLevel::ReproOnly {
        return Ok(());
    }
    if config.workspace.test_paths.is_empty() {
        return Err(refusal(
            RuleId::ScopeAllowed,
            Some("Adoption Level 0 (repro_only) requires non-empty `workspace.test_paths`"),
        ));
    }
    for (tid, tspec) in &spec.tasks {
        for file in &tspec.files {
            if !is_safe_tree_relative_path(&file.path)
                || !scope_pattern_contained_in(&file.path, &config.workspace.test_paths)
            {
                return Err(refusal(
                    RuleId::ScopeAllowed,
                    Some(&format!(
                        "spec proof file `{}` for step `{tid}` is outside `workspace.test_paths` under Adoption Level 0 (repro_only)",
                        file.path
                    )),
                ));
            }
        }
    }
    Ok(())
}

/// Directionally checks whether every path matched by `scope_pat` is contained inside at least
/// one pattern in `allowed_patterns` (never accepting a broader parent pattern such as `src/**`
/// when only `src/tests/**` is allowed).
pub(crate) fn scope_pattern_contained_in(scope_pat: &str, allowed_patterns: &[String]) -> bool {
    if allowed_patterns.is_empty() {
        return false;
    }
    let clean = scope_pat
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/');
    if clean.is_empty()
        || clean.starts_with('/')
        || clean.contains('\\')
        || clean.split('/').any(|seg| seg == ".." || seg == ".")
    {
        return false;
    }
    let has_wildcards =
        |s: &str| s.contains('*') || s.contains('?') || s.contains('[') || s.contains('{');
    let clean_is_broad = clean == "*" || clean == "**" || clean == "tree";
    let clean_has_wildcards = has_wildcards(clean);
    for pat in allowed_patterns {
        let p = pat.trim().trim_start_matches("./").trim_end_matches('/');
        if p.is_empty() {
            continue;
        }
        if p == "**" || p == "tree" {
            return true;
        }
        if clean_is_broad {
            continue;
        }
        if clean == p {
            return true;
        }
        if let Some(dir) = p.strip_suffix("/**") {
            if !has_wildcards(dir) && (clean == dir || clean.starts_with(&format!("{dir}/"))) {
                return true;
            }
            // Support recursive glob allow-patterns such as `**/tests/**` when `clean` names a
            // concrete directory subtree `crates/foo/tests/**` (or concrete file inside it).
            if let Some(clean_dir) = clean.strip_suffix("/**") {
                if !has_wildcards(clean_dir) {
                    if let Ok(g) = GlobBuilder::new(p).literal_separator(true).build() {
                        if g.compile_matcher()
                            .is_match(format!("{clean_dir}/__probe__"))
                        {
                            return true;
                        }
                    }
                }
            }
        } else if !has_wildcards(p) && clean.starts_with(&format!("{p}/")) {
            return true;
        }
        if !clean_has_wildcards {
            if let Ok(g) = GlobBuilder::new(p).literal_separator(true).build() {
                if g.compile_matcher().is_match(clean) {
                    return true;
                }
            }
        }
    }
    false
}

/// Validates a submitted [`SpecDocument`] against an accepted [`PlanDocument`] (`spec-covers-plan`).
pub fn validate_spec_against_plan(
    spec: &SpecDocument,
    plan: &PlanDocument,
) -> Result<(), ToolRefusal> {
    if spec.tasks.is_empty() {
        return Err(refusal(
            RuleId::Shape,
            Some("`spec` must define proofs for at least one step"),
        ));
    }
    let scopes: BTreeMap<&TaskId, &[String]> = plan
        .steps
        .iter()
        .map(|t| (&t.id, t.scope.as_slice()))
        .collect();
    let mut files = ProofFiles::default();
    for (tid, tspec) in &spec.tasks {
        let Some(scope) = scopes.get(tid) else {
            return Err(refusal(
                RuleId::SpecCoversPlan,
                Some(&format!("spec references unknown task `{tid}`")),
            ));
        };
        if tspec.tests.is_empty() {
            return Err(refusal(
                RuleId::SpecCoversPlan,
                Some(&format!("spec for step `{tid}` declares no tests")),
            ));
        }
        for file in &tspec.files {
            if !is_safe_tree_relative_path(&file.path) {
                return Err(refusal(
                    RuleId::ProtectedPaths,
                    Some(&format!(
                        "spec file `{}` must be a clean relative path inside the worktree",
                        file.path
                    )),
                ));
            }
            let path = plan_file(&file.path);
            if is_hard_protected_path(&path) || !path_in_scope_list(&path, scope) {
                return Err(refusal(
                    RuleId::SpecCoversPlan,
                    Some(&format!(
                        "spec file `{}` is outside task `{tid}` scope",
                        file.path
                    )),
                ));
            }
        }
        files
            .include(tspec)
            .map_err(|problem| refusal(RuleId::SpecCoversPlan, Some(&problem)))?;
    }
    Ok(())
}

/// The engine installs proofs before a worker opens. Check each concrete
/// path under the same policy and approvals as a task's own edits.
/// Return the checked document with the same relative paths Git uses.
/// Event digests remain bound to the original, unmodified submission.
pub(crate) fn validate_spec_for_run(
    mut spec: SpecDocument,
    plan: &PlanDocument,
    config: &RunConfig,
    approved: &BTreeSet<String>,
) -> Result<SpecDocument, ToolRefusal> {
    validate_spec_against_plan(&spec, plan)?;
    for task in &plan.steps {
        let Some(proofs) = spec.tasks.get_mut(&task.id) else {
            continue;
        };
        let grants = approved_task_paths(&task.scope, approved);
        for file in &mut proofs.files {
            file.path = plan_file(&file.path);
            let path = file.path.as_str();
            let protected = path_matches_pattern_list(path, &config.permissions.paths_deny)
                || path_matches_pattern_list(path, &config.judges);
            if path_matches_pattern_list(path, &config.permissions.org_paths_deny)
                || (protected && !path_matches_pattern_list(path, &grants))
            {
                return Err(refusal(
                    RuleId::ProtectedPaths,
                    Some(&format!(
                        "Proof file `{}` is protected for step `{}`",
                        path.escape_debug(),
                        task.id
                    )),
                ));
            }
        }
    }
    Ok(spec)
}

/// Validates a submitted [`RecommendationDocument`] (`recommendation-valid`):
/// every gate option must exist in the workflow gate menu, `why` must be non-empty,
/// and every cited `evidence` path must exist inside `tree`.
pub fn validate_recommendation(
    rec: &RecommendationDocument,
    gate_menus: &BTreeMap<GateId, BTreeSet<OptionId>>,
    tree: &Path,
) -> Result<(), ToolRefusal> {
    if rec.gates.is_empty() {
        return Err(refusal(
            RuleId::RecommendationValid,
            Some("recommendation must cover at least one gate"),
        ));
    }
    for (gid, item) in &rec.gates {
        let Some(allowed_opts) = gate_menus.get(gid) else {
            return Err(refusal(
                RuleId::RecommendationValid,
                Some(&format!("gate `{gid}` is not recommended by this node")),
            ));
        };
        if !allowed_opts.contains(&item.option) {
            return Err(refusal(
                RuleId::RecommendationValid,
                Some(&format!(
                    "option `{}` is not offered by gate `{gid}`",
                    item.option
                )),
            ));
        }
        if item.why.trim().is_empty() {
            return Err(refusal(
                RuleId::RecommendationValid,
                Some(&format!("recommendation for gate `{gid}` has empty `why`")),
            ));
        }
        for ev in &item.evidence {
            // Accept `path` or `path:line` syntax.
            let raw_path = ev.split(':').next().unwrap_or(ev).trim();
            if !is_safe_tree_relative_path(raw_path) || !tree.join(raw_path).exists() {
                return Err(refusal(
                    RuleId::RecommendationValid,
                    Some(&format!(
                        "evidence path `{ev}` does not exist in the worktree"
                    )),
                ));
            }
        }
    }
    Ok(())
}

/// Validates a submitted [`yunta_domain::document::QuestionsDocument`] (`shape`):
/// non-empty question list, unique question IDs, non-empty prompt text, non-empty choice
/// values for `Choice` questions, and valid `assumes` defaults matching the question type.
pub fn validate_questions(
    doc: &yunta_domain::document::QuestionsDocument,
) -> Result<(), ToolRefusal> {
    use yunta_domain::document::{parse_bool_answer, QuestionType};

    if doc.questions.is_empty() {
        return Err(refusal(
            RuleId::Shape,
            Some("`questions` document must include at least one question"),
        ));
    }
    let mut seen_ids = BTreeSet::new();
    for q in &doc.questions {
        if !seen_ids.insert(q.id.as_str().to_string()) {
            return Err(refusal(
                RuleId::Shape,
                Some(&format!("duplicate question id `{}`", q.id)),
            ));
        }
        if q.text.trim().is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some(&format!("question `{}` cannot have empty `text`", q.id)),
            ));
        }
        match q.kind {
            QuestionType::Choice => {
                if q.values.is_empty() || q.values.iter().any(|v| v.trim().is_empty()) {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!(
                            "choice question `{}` must declare non-empty `values`",
                            q.id
                        )),
                    ));
                }
                if let Some(ref assumed) = q.assumes {
                    if !assumed.trim().is_empty() && !q.values.iter().any(|v| v == assumed) {
                        return Err(refusal(
                            RuleId::Shape,
                            Some(&format!(
                                "question `{}` `assumes` value `{assumed}` is not in `values`",
                                q.id
                            )),
                        ));
                    }
                }
            }
            QuestionType::Bool => {
                if let Some(ref assumed) = q.assumes {
                    if !assumed.trim().is_empty() && parse_bool_answer(assumed).is_none() {
                        return Err(refusal(
                            RuleId::Shape,
                            Some(&format!(
                                "boolean question `{}` has invalid `assumes` value `{assumed}`",
                                q.id
                            )),
                        ));
                    }
                }
            }
            QuestionType::Text => {}
        }
    }
    Ok(())
}

/// Scans added diff lines for disallowed lint/check silencer patterns from `config.silencers`.
pub fn detect_added_silencers(unified_diff: &str, patterns: &[String]) -> Vec<String> {
    if patterns.is_empty() {
        return Vec::new();
    }
    let compiled: Vec<(&str, Regex)> = patterns
        .iter()
        .filter_map(|p| Regex::new(p).ok().map(|r| (p.as_str(), r)))
        .collect();
    if compiled.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for line in unified_diff.lines() {
        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }
        let added = line.get(1..).unwrap_or("");
        for (pat, re) in &compiled {
            if re.is_match(added) {
                hits.push(format!("`{pat}` matched `{}`", added.trim()));
            }
        }
    }
    hits
}

/// The place of `ptr` in `document`. A field that its object leaves out is there to be filled,
/// because a refusal also names by its pointer what is missing.
fn place_of<'a>(document: &'a mut Value, ptr: &str) -> Option<&'a mut Value> {
    let (parent, field) = ptr.rsplit_once('/')?;
    if let Value::Object(fields) = document.pointer_mut(parent)? {
        let field = field.replace("~1", "/").replace("~0", "~");
        fields.entry(field).or_insert(Value::Null);
    }
    document.pointer_mut(ptr)
}

/// Applies a JSON Pointer `path` or `step_id` patch onto `previous` submission JSON.
pub fn apply_submission_patch(
    previous: &Value,
    path: Option<&str>,
    step_id: Option<&str>,
    replacement: Value,
) -> Result<Value, ToolRefusal> {
    let mut updated = previous.clone();
    if let Some(id) = step_id {
        let Some(steps) = updated.get_mut("steps").and_then(Value::as_array_mut) else {
            return Err(refusal(
                RuleId::Shape,
                Some("previous submission has no `steps` array to patch by `step_id`"),
            ));
        };
        let Some(slot) = steps
            .iter_mut()
            .find(|step| step.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(refusal(
                RuleId::Shape,
                Some(&format!("step `{id}` not found in previous submission")),
            ));
        };
        *slot = replacement;
        return Ok(updated);
    }

    if let Some(ptr) = path {
        if ptr.is_empty() || ptr == "/" {
            return Ok(replacement);
        }
        let Some(slot) = place_of(&mut updated, ptr) else {
            return Err(refusal(
                RuleId::Shape,
                Some(&format!(
                    "JSON Pointer `{ptr}` not found in previous submission"
                )),
            ));
        };
        *slot = replacement;
        return Ok(updated);
    }

    Err(refusal(
        RuleId::Shape,
        Some("pass either `path` (JSON Pointer) or `step_id` to `patch_submission`"),
    ))
}

/// Returns `true` iff `raw` is a non-empty relative path with no leading `/`, no `\`,
/// and no `..` / root / prefix components that could escape the worktree.
pub fn is_safe_tree_relative_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\\') {
        return false;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return false,
        }
    }
    has_normal
}

/// Checks whether `rel_path` matches at least one literal path, directory prefix, or glob
/// pattern in `patterns` (without special-casing `tree`).
pub fn path_matches_pattern_list(rel_path: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let clean = rel_path.trim().trim_start_matches("./");
    if clean.is_empty() {
        return false;
    }
    for pat in patterns {
        let p = pat.trim().trim_start_matches("./").trim_end_matches('/');
        if p.is_empty() {
            continue;
        }
        if clean == p || clean.starts_with(&format!("{p}/")) {
            return true;
        }
        if let Some(dir) = p.strip_suffix("/**") {
            if clean == dir || clean.starts_with(&format!("{dir}/")) {
                return true;
            }
        }
        if let Some(clean_dir) = clean.strip_suffix("/**") {
            if p == clean_dir || p.starts_with(&format!("{clean_dir}/")) {
                return true;
            }
        }
        if let Ok(g) = GlobBuilder::new(p).literal_separator(true).build() {
            if g.compile_matcher().is_match(clean) {
                return true;
            }
        }
    }
    false
}

/// Checks whether `rel_path` matches at least one glob or prefix entry in `scope`.
pub fn path_in_scope_list(rel_path: &str, scope: &[String]) -> bool {
    if scope.is_empty() || !is_safe_tree_relative_path(rel_path) {
        return false;
    }
    let clean = rel_path.trim().trim_start_matches("./");
    for pat in scope {
        let p = pat.trim().trim_start_matches("./");
        if p == "*" || p == "**" || p == "tree" || p == clean {
            return true;
        }
        if let Some(dir) = p.strip_suffix("/**") {
            if clean == dir || clean.starts_with(&format!("{dir}/")) {
                return true;
            }
        }
        if let Some(clean_dir) = clean.strip_suffix("/**") {
            if p == clean_dir || p.starts_with(&format!("{clean_dir}/")) {
                return true;
            }
        }
        if clean.starts_with(&format!("{p}/")) {
            return true;
        }
        if let Ok(g) = GlobBuilder::new(p).literal_separator(true).build() {
            if g.compile_matcher().is_match(clean) {
                return true;
            }
        }
    }
    false
}

/// Returns `true` if `rel_path` points into `.git`, `.yunta`, or repository instruction files
/// (`AGENTS.md`, `CLAUDE.md`) that sessions may never write directly.
pub fn is_hard_protected_path(rel_path: &str) -> bool {
    let clean = rel_path.trim().trim_start_matches("./");
    clean == ".git"
        || clean.starts_with(".git/")
        || clean == ".yunta"
        || clean.starts_with(".yunta/")
        || clean == "AGENTS.md"
        || clean.ends_with("/AGENTS.md")
        || clean == "CLAUDE.md"
        || clean.ends_with("/CLAUDE.md")
}

/// Returns `true` if `raw` is a broad or leading-wildcard glob (such as `*`, `**`, `**/*`,
/// `*/**`, or `[a-z]*/**`) that overlaps protected top-level paths and cannot be used in
/// `request_scope`.
pub(crate) fn is_broad_or_leading_wildcard(raw: &str) -> bool {
    let clean = raw.trim().trim_start_matches("./");
    if clean.is_empty() {
        return true;
    }
    if matches!(clean, "*" | "**" | "**/*" | "*/**") {
        return true;
    }
    let first_seg = clean.split('/').next().unwrap_or("");
    first_seg.contains('*')
        || first_seg.contains('?')
        || first_seg.contains('[')
        || first_seg.contains('{')
        || first_seg.contains('}')
}

fn check_deps_acyclic(deps: &BTreeMap<TaskId, BTreeSet<TaskId>>) -> Result<(), ToolRefusal> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Color {
        White,
        Gray,
        Black,
    }
    fn visit(
        node: &TaskId,
        deps: &BTreeMap<TaskId, BTreeSet<TaskId>>,
        color: &mut BTreeMap<TaskId, Color>,
    ) -> Result<(), ToolRefusal> {
        color.insert(node.clone(), Color::Gray);
        if let Some(neighbors) = deps.get(node) {
            for next in neighbors {
                match color.get(next).copied().unwrap_or(Color::White) {
                    Color::Gray => {
                        return Err(refusal(
                            RuleId::DependsAcyclic,
                            Some(&format!("cycle detected involving `{node}` -> `{next}`")),
                        ));
                    }
                    Color::White => visit(next, deps, color)?,
                    Color::Black => {}
                }
            }
        }
        color.insert(node.clone(), Color::Black);
        Ok(())
    }

    let mut color = BTreeMap::new();
    for id in deps.keys() {
        if color.get(id).copied().unwrap_or(Color::White) == Color::White {
            visit(id, deps, &mut color)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use yunta_testkit::plans;

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/tools/session_handler.rs`
    #[test]
    fn overlapping_tasks_cannot_replace_a_proof_with_different_contents() {
        let mut plan = plans::parser();
        let mut other = plan.steps[0].clone();
        other.id = TaskId::parse("second").unwrap();
        other.depends_on = vec![plan.steps[0].id.clone()];
        plan.steps.push(other.clone());
        let mut spec = SpecDocument::example();
        let mut proofs = spec.tasks[&plan.steps[0].id].clone();
        proofs.files[0].path = "./tests/parse.rs".into();
        spec.tasks.insert(other.id.clone(), proofs.clone());
        validate_spec_against_plan(&spec, &plan).unwrap();
        proofs.files[0].content = "unrelated test".into();
        spec.tasks.insert(other.id, proofs);
        let err = validate_spec_against_plan(&spec, &plan).unwrap_err();
        assert_eq!(err.rule, RuleId::SpecCoversPlan);
        assert!(!err.why.contains("unrelated test"));
    }

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/tools/session_handler.rs`
    #[test]
    fn a_broad_task_scope_cannot_grant_proof_writes_on_protected_paths() {
        let mut plan = plans::parser();
        let mut spec = SpecDocument::example();
        spec.tasks.values_mut().next().unwrap().files[0].path = "./tests//./parse.rs".into();
        let mut cfg = Config::default();
        let file = "tests/parse.rs".to_string();
        cfg.run.judges.push(file.clone());
        let approved = BTreeSet::from([file.clone()]);
        let validate = |plan: &PlanDocument, cfg: &Config, grants: &BTreeSet<String>| {
            validate_spec_for_run(spec.clone(), plan, &cfg.run, grants)
                .map(|_| ())
                .map_err(|e| e.rule)
        };
        assert_eq!(
            validate(&plan, &cfg, &BTreeSet::new()),
            Err(RuleId::ProtectedPaths)
        );
        assert_eq!(validate(&plan, &cfg, &approved), Ok(()));
        plan.steps[0].scope = vec!["**".into()];
        assert_eq!(
            validate(&plan, &cfg, &approved),
            Err(RuleId::ProtectedPaths)
        );
        cfg.run.judges.clear();
        cfg.run.permissions.paths_deny.push("tests/*.rs".into());
        assert_eq!(
            validate(&plan, &cfg, &approved),
            Err(RuleId::ProtectedPaths)
        );
        plan.steps[0].scope = vec![file];
        assert_eq!(validate(&plan, &cfg, &approved), Ok(()));
        cfg.run.permissions.org_paths_deny.push("tests/**".into());
        assert_eq!(
            validate(&plan, &cfg, &approved),
            Err(RuleId::ProtectedPaths)
        );
    }

    /// Reached by: `crates/engine/src/tools/session_handler.rs`, `crates/workspace/src/manager.rs`
    #[test]
    fn proof_overlays_cannot_copy_the_solution_under_another_name() {
        let check = |plan: &PlanDocument| {
            let raw = serde_json::to_value(plan).unwrap();
            validate_tasks_static(plan, &raw, &Config::default(), None, &[], true)
                .map(|_| ())
                .map_err(|err| err.rule)
        };
        let mut plan = plans::parser();
        plan.steps[0].criteria[0] = TaskCriterion::Cmd {
            cmd: "grep -q fixed src/parse.rs".into(),
            proves: "The parser handles empty input".into(),
            proof: vec!["tests/parse.rs".into(), "./src//./parse.rs".into()],
            guard: false,
            environment: None,
        };
        assert_eq!(check(&plan), Err(RuleId::ProofDeclared));

        plan.steps[0].changes[0].at = "./src/./parse.rs".into();
        plan.steps[0].criteria[0] = TaskCriterion::Run {
            run: yunta_domain::id::CommandName::parse("verify").unwrap(),
            proves: "The parser handles empty input".into(),
            proof: vec!["src/parse.rs".into()],
            guard: false,
            environment: None,
        };
        assert_eq!(check(&plan), Err(RuleId::ProofDeclared));

        let mut separate = plan.steps[0].changes[0].clone();
        separate.at = "src/error.rs".into();
        plan.steps[0].changes.push(separate);
        assert_eq!(check(&plan), Ok(()));

        let mut other = plan.steps[0].clone();
        other.id = TaskId::parse("consumer").unwrap();
        plan.steps.push(other);
        assert_eq!(check(&plan), Err(RuleId::ShapesOwned));
    }

    #[test]
    fn validates_tasks_rules_and_catches_cycles_missing_proof_and_unproven() {
        let cfg = Config::default();
        let valid = plans::parser();
        let raw = serde_json::to_value(&valid).unwrap();
        assert!(validate_tasks_static(&valid, &raw, &cfg, None, &[], true).is_ok());

        let mut revised = valid.clone();
        let mut edit = revised.steps[0].changes[0].clone();
        edit.at = "tests//./parse.rs".into();
        revised.steps[0].changes.push(edit);
        let mut spec = SpecDocument::example();
        spec.tasks.values_mut().next().unwrap().files[0].path = "./tests/parse.rs".into();
        let revision = serde_json::to_value(&revised).unwrap();
        let err =
            validate_tasks_static(&revised, &revision, &cfg, Some(&spec), &[], true).unwrap_err();
        assert_eq!(err.rule, RuleId::PlanAgainstSpec);

        // Missing `proof` key -> ProofDeclared
        let mut no_proof = raw.clone();
        no_proof["steps"][0]["criteria"][0]
            .as_object_mut()
            .unwrap()
            .remove("proof");
        let parsed: PlanDocument = serde_json::from_value(no_proof.clone()).unwrap();
        let err = validate_tasks_static(&parsed, &no_proof, &cfg, None, &[], true).unwrap_err();
        assert_eq!(err.rule, RuleId::ProofDeclared);

        // Guard-only without unproven -> UnprovenDeclared
        let mut guard_only = raw.clone();
        guard_only["steps"][0]["criteria"][0]["guard"] = json!(true);
        let parsed_g: PlanDocument = serde_json::from_value(guard_only.clone()).unwrap();
        let err_g =
            validate_tasks_static(&parsed_g, &guard_only, &cfg, None, &[], true).unwrap_err();
        assert_eq!(err_g.rule, RuleId::UnprovenDeclared);

        // Protected scope -> ScopeAllowed
        let mut bad_scope = valid.clone();
        bad_scope.steps[0].scope.push(".yunta/config.yaml".into());
        let err_s = validate_tasks_static(&bad_scope, &raw, &cfg, None, &[], true).unwrap_err();
        assert_eq!(err_s.rule, RuleId::ScopeAllowed);
    }

    #[test]
    fn a_patch_lands_on_the_field_or_the_step_it_names() {
        let base = serde_json::to_value(plans::parser()).unwrap();
        let patched =
            apply_submission_patch(&base, Some("/claim"), None, json!("Updated claim")).unwrap();
        assert_eq!(patched["claim"], "Updated claim");

        let mut step = base["steps"][0].clone();
        step["title"] = json!("Another title");
        let id = step["id"].as_str().unwrap();
        let patched = apply_submission_patch(&base, None, Some(id), step.clone()).unwrap();
        assert_eq!(patched["steps"][0], step);
        assert_eq!(patched["claim"], base["claim"]);
        let nobody = apply_submission_patch(&base, None, Some("nobody"), step.clone());
        assert_eq!(nobody.unwrap_err().rule, RuleId::Shape);
    }

    #[test]
    fn a_patch_fills_a_field_the_plan_leaves_out_and_invents_no_place() {
        let mut base = serde_json::to_value(plans::parser()).unwrap();
        let ask = json!({ "what": "Delete the old table?" });
        let patch = |path| apply_submission_patch(&base, Some(path), None, ask.clone());

        let patched = patch("/steps/0/ask_first").unwrap();
        assert_eq!(patched["steps"][0]["ask_first"], ask);
        for nowhere in [
            "/steps/9",
            "/steps/9/ask_first",
            "/none/ask_first",
            "ask_first",
        ] {
            assert_eq!(patch(nowhere).unwrap_err().rule, RuleId::Shape, "{nowhere}");
        }

        base["steps"][0]["ask_first"] = patched["steps"][0]["ask_first"].clone();
        assert_eq!(base, patched, "nothing else moves");
    }

    #[test]
    fn detects_added_silencers_in_diff_only() {
        let diff = "-#[allow(dead_code)]\n+#[allow(clippy::all)]\n unchanged\n";
        let hits = detect_added_silencers(diff, &[r"#\[allow\(".to_string()]);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].contains("clippy::all"));
    }

    #[test]
    fn adoption_level_0_enforces_directional_scope_containment_and_spec_proof_paths() {
        let allowed = vec!["src/tests/**".to_string()];
        // Broader parent scope must NEVER match a narrower test_paths allowlist.
        assert!(!scope_pattern_contained_in("src/**", &allowed));
        assert!(!scope_pattern_contained_in("src/main.rs", &allowed));
        assert!(!scope_pattern_contained_in("**", &allowed));
        assert!(!scope_pattern_contained_in(
            "src/tests/../main.rs",
            &allowed
        ));
        assert!(!scope_pattern_contained_in("src\\tests\\a.rs", &allowed));
        // Exact and narrower patterns inside `src/tests/**` are allowed.
        assert!(scope_pattern_contained_in("src/tests/**", &allowed));
        assert!(scope_pattern_contained_in("src/tests/unit/**", &allowed));
        assert!(scope_pattern_contained_in("src/tests/a.rs", &allowed));

        let recursive_allowed = vec!["**/tests/**".to_string()];
        assert!(scope_pattern_contained_in(
            "crates/foo/tests/**",
            &recursive_allowed
        ));
        assert!(!scope_pattern_contained_in(
            "crates/foo/**",
            &recursive_allowed
        ));

        let mut cfg = Config::default();
        cfg.run.workspace.test_paths = allowed;
        let mut bad_plan = plans::parser();
        bad_plan.steps[0].scope = vec!["src/**".to_string()];
        let err = validate_adoption_level_0_tasks(
            yunta_domain::ingestion::AdoptionLevel::ReproOnly,
            &bad_plan,
            &cfg.run,
        )
        .unwrap_err();
        assert_eq!(err.rule, RuleId::ScopeAllowed);

        let mut bad_spec = SpecDocument {
            tasks: BTreeMap::new(),
        };
        bad_spec.tasks.insert(
            bad_plan.steps[0].id.clone(),
            yunta_domain::document::TaskSpec {
                files: vec![yunta_domain::document::SpecFile {
                    path: "src/main.rs".to_string(),
                    content: "fn main() {}".to_string(),
                }],
                tests: vec![yunta_domain::document::SpecTest {
                    cmd: "true".to_string(),
                    proves: "proof".to_string(),
                }],
            },
        );
        let spec_err = validate_adoption_level_0_spec(
            yunta_domain::ingestion::AdoptionLevel::ReproOnly,
            &bad_spec,
            &cfg.run,
        )
        .unwrap_err();
        assert_eq!(spec_err.rule, RuleId::ScopeAllowed);
    }
}
