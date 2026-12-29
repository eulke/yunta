//! Submission validation rules (`tasks`, `spec`, `recommendation`, `findings`,
//! scope, protected paths, silencers, and `patch_submission` patching).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::Path;

use globset::GlobBuilder;
use regex::Regex;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
use yunta_domain::breakdown::counted;
use yunta_domain::config::RunConfig;
use yunta_domain::document::{
    split_lines, DocumentKind, FindingsDocument, Passage, QuestionsDocument,
    RecommendationDocument, SpecDocument, TaskCriterion,
};
use yunta_domain::id::{GateId, OptionId, TaskId};
use yunta_domain::ingestion::{validate_adoption_level_2_tasks, AdoptionLevel};
use yunta_domain::path_pattern::path_matches_pattern_list;
use yunta_domain::plan::check::{faults, PlanRule};
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::protected::is_closed_to_all;
use yunta_domain::shape;

/// What is wrong with a document somebody handed in: each mistake at its pointer, with the rule it
/// breaks.
#[derive(Debug, Default)]
pub(crate) struct Mistakes(Vec<(RuleId, String)>);

impl Mistakes {
    pub(crate) fn add(&mut self, rule: RuleId, at: impl Display, says: impl Display) {
        self.0.push((rule, format!("{at}: {says}")));
    }

    /// Adds the steps that say they prove nothing where the project asks every step for its proof.
    pub(crate) fn unproven_at(
        &mut self,
        level: AdoptionLevel,
        plan: &PlanDocument,
        is_merge_repair: bool,
    ) {
        let found = validate_adoption_level_2_tasks(level, plan, is_merge_repair);
        for says in found.err().into_iter().flatten() {
            self.add(RuleId::UnprovenDeclared, "/steps", says);
        }
    }

    /// Refuses once, with every line and with what mends each kind of mistake. The refusal carries
    /// the rule of the first line.
    pub(crate) fn refuse(self) -> Result<(), ToolRefusal> {
        let Some((first, _)) = self.0.first() else {
            return Ok(());
        };
        let rule = *first;
        let (mut mends, mut lines) = (Vec::new(), Vec::new());
        for (rule, line) in self.0 {
            let mend = refusal(rule, None).remedy;
            if !mends.contains(&mend) {
                mends.push(mend);
            }
            lines.push(line);
        }
        Err(ToolRefusal {
            rule,
            why: lines.join("\n"),
            remedy: mends.join(" "),
        })
    }
}

/// Whether `value` reads as a document of `kind`. A text is any text.
pub(crate) fn has_the_shape_of(kind: DocumentKind, value: &Value) -> Result<(), ToolRefusal> {
    match kind {
        DocumentKind::Tasks => read_as::<PlanDocument>(value).map(drop),
        DocumentKind::Spec => read_as::<SpecDocument>(value).map(drop),
        DocumentKind::Findings => read_as::<FindingsDocument>(value).map(drop),
        DocumentKind::Questions => read_as::<QuestionsDocument>(value).map(drop),
        DocumentKind::Recommendation => read_as::<RecommendationDocument>(value).map(drop),
        DocumentKind::Text => Ok(()),
    }
}

/// Reads what a session handed in as a `T`, or refuses it once with every mistake of its shape.
pub(crate) fn read_as<T: DeserializeOwned + JsonSchema>(
    handed_in: &Value,
) -> Result<T, ToolRefusal> {
    shape::read(handed_in).map_err(|misfits| {
        let lines = misfits
            .iter()
            .map(|misfit| (RuleId::Shape, misfit.to_string()));
        match Mistakes(lines.collect()).refuse() {
            Err(refused) => refused,
            Ok(()) => refusal(RuleId::Shape, None),
        }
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
/// that line is not there. A work item, a message or a log somewhere else names no such line.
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
    let lines = counted(has, "line", "lines");
    (last > has).then(|| format!("`{path}` has {lines} and no line {last}"))
}

/// Where a plan goes once it is handed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanGoes {
    /// Nowhere in this run. It is for whoever reads it.
    Nowhere,
    /// To a step that builds it one step at a time, and stops where the plan says.
    StepByStep,
    /// To one agent that builds all of it in one go. Nothing stops it in the middle.
    ToOneAgent,
}

/// What a run asks of a plan that is handed in, beyond what the plan says of itself.
#[derive(Debug)]
pub(crate) struct PlanAsked<'a> {
    pub(crate) tree: &'a Path,
    pub(crate) config: &'a RunConfig,
    pub(crate) goes: PlanGoes,
    pub(crate) accepted_spec: Option<&'a SpecDocument>,
    /// The places the project protects where this step may propose changes for a person to agree to.
    pub(crate) allows_protected_proposal: &'a [String],
}

impl PlanAsked<'_> {
    /// Adds to `wrong` all that keeps `plan` from being accepted, and gives the judges that its
    /// steps name, which a person agrees to. `raw` is the plan as it was handed in.
    ///
    /// What a step declares is always checked. What it leaves out is asked for only where an agent
    /// of the run builds it: nobody runs the criteria of a step somebody else does, nor of any step
    /// of a plan the run does not build.
    pub(crate) fn find(
        &self,
        plan: &PlanDocument,
        raw: &Value,
        wrong: &mut Mistakes,
    ) -> Vec<String> {
        self.what_it_says(plan, wrong);
        self.shapes(plan, wrong);
        self.order(plan, wrong);
        self.proofs(plan, raw, wrong);
        let judges = self.places(plan, wrong);
        self.accepted_proofs(plan, wrong);
        self.stops(plan, wrong);
        judges
    }

    /// Whether the run runs the criteria of `step`.
    fn proves(&self, step: &PlanStep) -> bool {
        self.goes == PlanGoes::StepByStep && step.is_built()
    }

    /// What [`faults`] finds, and a reason that comes from a line the tree does not have.
    fn what_it_says(&self, plan: &PlanDocument, wrong: &mut Mistakes) {
        for fault in faults(plan) {
            wrong.add(rule_of(fault.rule), fault.at, fault.says);
        }
        for (nth, from) in plan.why.from.iter().enumerate() {
            if let Some(says) = missing_line(self.tree, from) {
                wrong.add(RuleId::PlanNames, format!("/why/from/{nth}"), says);
            }
        }
    }

    fn shapes(&self, plan: &PlanDocument, wrong: &mut Mistakes) {
        for (nth, shape) in plan.shapes.iter().enumerate() {
            let at = format!("/shapes/{nth}");
            let Some(owner) = plan.step(&shape.owner) else {
                let says = format!("the plan has no step `{}`", shape.owner);
                wrong.add(RuleId::ShapesOwned, format!("{at}/owner"), says);
                continue;
            };
            let has_a_scope = self.proves(owner) || !owner.scope.is_empty();
            if has_a_scope && !path_in_scope_list(&plan_file(&shape.file), &owner.scope) {
                let says = format!("it is outside the scope of step `{}`, its owner", owner.id);
                wrong.add(RuleId::ShapesOwned, format!("{at}/file"), says);
            }
        }
    }

    /// Each step waits for what it needs, and only the owner of a shape changes its file.
    fn order(&self, plan: &PlanDocument, wrong: &mut Mistakes) {
        let mut waits_for: BTreeMap<&TaskId, BTreeSet<&TaskId>> = BTreeMap::new();
        for (nth, step) in plan.steps.iter().enumerate() {
            let at = format!("/steps/{nth}");
            let mut before = BTreeSet::new();
            for (place, other) in step.depends_on.iter().enumerate() {
                if *other == step.id {
                    let at = format!("{at}/depends_on/{place}");
                    wrong.add(RuleId::DependsAcyclic, at, "a step cannot wait for itself");
                } else {
                    before.insert(other);
                }
            }
            for (place, used) in step.uses.iter().enumerate() {
                match plan.shapes.iter().find(|shape| shape.name == *used) {
                    Some(shape) if shape.owner != step.id => {
                        before.insert(&shape.owner);
                    }
                    Some(_) => {}
                    None => {
                        let says = format!("the plan has no shape `{used}`");
                        wrong.add(RuleId::ShapesOwned, format!("{at}/uses/{place}"), says);
                    }
                }
            }
            for (place, change) in step.changes.iter().enumerate() {
                let file = plan_file(&change.at);
                // One whose owner is no step has its own line already.
                let of_others = plan
                    .shapes
                    .iter()
                    .filter(|shape| shape.owner != step.id && plan.step(&shape.owner).is_some());
                for shape in of_others.filter(|shape| plan_file(&shape.file) == file) {
                    let (name, owner) = (&shape.name, &shape.owner);
                    let says =
                        format!("only step `{owner}` changes it: it owns the shape `{name}`");
                    wrong.add(
                        RuleId::ShapesOwned,
                        format!("{at}/changes/{place}/at"),
                        says,
                    );
                }
            }
            waits_for.insert(&step.id, before);
        }
        if let Some((step, other)) = closes_a_circle(&waits_for) {
            let nth = plan.steps.iter().position(|each| each.id == *step);
            let at = format!("/steps/{}/depends_on", nth.unwrap_or_default());
            let says = format!("step `{step}` waits for `{other}`, which waits for it");
            wrong.add(RuleId::DependsAcyclic, at, says);
        }
    }

    fn proofs(&self, plan: &PlanDocument, raw: &Value, wrong: &mut Mistakes) {
        for (nth, step) in plan.steps.iter().enumerate() {
            let at = format!("/steps/{nth}");
            if self.proves(step) && step.criteria.is_empty() {
                let says = format!("step `{}` has none, so nothing proves it", step.id);
                wrong.add(RuleId::CriteriaPresent, format!("{at}/criteria"), says);
                continue;
            }
            let changes: BTreeSet<_> = step.changes.iter().map(|c| plan_file(&c.at)).collect();
            let mut only_guards = true;
            for (place, criterion) in step.criteria.iter().enumerate() {
                let proof = match criterion {
                    TaskCriterion::Cmd { guard: true, .. }
                    | TaskCriterion::Run { guard: true, .. } => continue,
                    TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => {
                        Some(proof)
                    }
                    TaskCriterion::Gone { .. } => None,
                };
                only_guards = false;
                let Some(proof) = proof else {
                    continue;
                };
                let at = format!("{at}/criteria/{place}/proof");
                // The type reads a criterion without it, and its author has to say which.
                if raw.pointer(&at).is_none() {
                    let says = "it is missing. Write `[]` when the command is enough by itself";
                    wrong.add(RuleId::ProofDeclared, &at, says);
                }
                let copied: BTreeSet<_> = proof.iter().map(|file| plan_file(file)).collect();
                if !changes.is_empty() && changes.is_subset(&copied) {
                    let says = "these files go on the base to see the criterion fail there, and \
                                every change of the step is among them, so the base would have the \
                                solution too: leave only the files that prove it";
                    wrong.add(RuleId::ProofDeclared, &at, says);
                }
            }
            let says_why = |text: &String| !text.trim().is_empty();
            if self.proves(step) && only_guards && !step.unproven.as_ref().is_some_and(says_why) {
                let says = format!(
                    "every criterion of step `{}` holds today, so say why none can fail before it",
                    step.id
                );
                wrong.add(RuleId::UnprovenDeclared, format!("{at}/unproven"), says);
            }
        }
    }

    /// The places its steps may write: what the scope of each one names, and the changes it tells
    /// where an agent of the run makes them.
    fn places(&self, plan: &PlanDocument, wrong: &mut Mistakes) -> Vec<String> {
        let permissions = &self.config.permissions;
        let mut judges = Vec::new();
        for (nth, step) in plan.steps.iter().enumerate() {
            let scope = step.scope.iter().enumerate();
            let scope = scope.map(|(place, named)| (format!("scope/{place}"), named));
            let is_changed_here = self.goes != PlanGoes::Nowhere && step.is_built();
            let changes = step.changes.iter().enumerate().filter(|_| is_changed_here);
            let changes = changes.map(|(place, it)| (format!("changes/{place}/at"), &it.at));
            for (field, named) in scope.chain(changes) {
                let at = format!("/steps/{nth}/{field}");
                let place = named.trim().trim_start_matches("./");
                if place.is_empty() || place.split('/').any(|part| part == "..") {
                    let says = format!("`{named}` is no place of the repository");
                    wrong.add(RuleId::ScopeAllowed, at, says);
                } else if is_closed_to_all(place)
                    || path_matches_pattern_list(place, &permissions.org_paths_deny)
                {
                    let says = format!("nobody can say yes to `{place}`: leave it out");
                    wrong.add(RuleId::ScopeAllowed, at, says);
                } else if path_matches_pattern_list(place, &permissions.paths_deny) {
                    if path_matches_pattern_list(place, self.allows_protected_proposal) {
                        judges.push(place.to_owned());
                    } else {
                        let says = format!("the project keeps `{place}` as it is: leave it out");
                        wrong.add(RuleId::ScopeAllowed, at, says);
                    }
                } else if path_matches_pattern_list(place, &self.config.judges) {
                    judges.push(place.to_owned());
                }
            }
        }
        judges
    }

    /// A plan that is written again keeps the proofs somebody already wrote for it.
    fn accepted_proofs(&self, plan: &PlanDocument, wrong: &mut Mistakes) {
        let Some(spec) = self.accepted_spec else {
            return;
        };
        let mut proves: BTreeMap<String, &TaskId> = BTreeMap::new();
        for (step, proofs) in &spec.tasks {
            if plan.step(step).is_none() {
                let says = format!("step `{step}` is gone, and its proofs are written already");
                wrong.add(RuleId::PlanAgainstSpec, "/steps", says);
            }
            let files = proofs.files.iter().map(|file| plan_file(&file.path));
            proves.extend(files.map(|file| (file, step)));
        }
        for (nth, step) in plan.steps.iter().enumerate() {
            for (place, change) in step.changes.iter().enumerate() {
                if let Some(proven) = proves.get(&plan_file(&change.at)) {
                    let at = format!("/steps/{nth}/changes/{place}/at");
                    let says = format!("it is a proof of step `{proven}`, written already");
                    wrong.add(RuleId::PlanAgainstSpec, at, says);
                }
            }
        }
    }

    /// A plan says to a person where it asks them, and the agent that builds it whole never does.
    fn stops(&self, plan: &PlanDocument, wrong: &mut Mistakes) {
        if self.goes != PlanGoes::ToOneAgent {
            return;
        }
        for at in plan.stops() {
            let says = "one agent builds the whole plan in one go, so nothing stops here";
            wrong.add(RuleId::PlanInOneGo, at, says);
        }
    }
}

/// Adds to `wrong` the scopes that are not within `workspace.test_paths`, where the project keeps its
/// agents to the tests (`repro_only`).
pub(crate) fn find_outside_the_tests(
    adoption_level: AdoptionLevel,
    plan: &PlanDocument,
    config: &RunConfig,
    wrong: &mut Mistakes,
) {
    if adoption_level != AdoptionLevel::ReproOnly {
        return;
    }
    let tests = &config.workspace.test_paths;
    if tests.is_empty() {
        let says = "this project lets an agent change only its tests, and `workspace.test_paths` \
                    names none";
        return wrong.add(RuleId::ScopeAllowed, "/steps", says);
    }
    for (nth, step) in plan.steps.iter().enumerate() {
        if !step.is_built() {
            continue;
        }
        let at = format!("/steps/{nth}/scope");
        if step.scope.is_empty() {
            let says = "name the tests it changes: this project lets an agent change only those";
            wrong.add(RuleId::ScopeAllowed, &at, says);
        }
        for (place, named) in step.scope.iter().enumerate() {
            let named = named.trim().trim_start_matches("./");
            if !scope_pattern_contained_in(named, tests) {
                let says = format!(
                    "`{named}` is outside `workspace.test_paths`, and this project lets an agent \
                     change only its tests"
                );
                wrong.add(RuleId::ScopeAllowed, format!("{at}/{place}"), says);
            }
        }
    }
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
    if spec.tasks.is_empty() && plan.steps.iter().any(PlanStep::is_built) {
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
        if plan.step(tid).is_some_and(|step| !step.is_built()) {
            return Err(refusal(
                RuleId::SpecCoversPlan,
                Some(&format!(
                    "somebody else does step `{tid}`, and nothing the run can check proves it"
                )),
            ));
        }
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
            if is_closed_to_all(&path) || !path_in_scope_list(&path, scope) {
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

/// The place in a list that the last part of a pointer names: `0` or `12`. Not `01` nor `+1`, which
/// name none.
fn place_in_a_list(name: &str) -> Option<usize> {
    let place: usize = name.parse().ok()?;
    (place.to_string() == name).then_some(place)
}

/// Puts `value` at `pointer` of `document`: over what is there, as a field its object leaves out,
/// because a refusal also names by its pointer what is missing, or at the end of a list for a
/// pointer that ends in `-`. `null` takes out what is there: no document says anything with it.
/// Nothing for a pointer that leads nowhere.
fn put(document: &mut Value, pointer: &str, value: Value) -> Option<()> {
    let (holder, name) = pointer.rsplit_once('/')?;
    match (document.pointer_mut(holder)?, value) {
        (Value::Object(fields), value) => {
            let name = name.replace("~1", "/").replace("~0", "~");
            if value.is_null() {
                fields.remove(&name);
            } else {
                fields.insert(name, value);
            }
        }
        (Value::Array(items), Value::Null) => {
            let nth = place_in_a_list(name).filter(|nth| *nth < items.len())?;
            items.remove(nth);
        }
        (Value::Array(items), value) if name == "-" => items.push(value),
        (Value::Array(items), value) => *items.get_mut(place_in_a_list(name)?)? = value,
        _ => return None,
    }
    Some(())
}

/// Applies a patch onto `previous` submission JSON: what `put` does at a JSON Pointer `path`, or at
/// the step of a plan with the id `step_id`.
pub fn apply_submission_patch(
    previous: &Value,
    path: Option<&str>,
    step_id: Option<&str>,
    replacement: Value,
) -> Result<Value, ToolRefusal> {
    let refuse = |why: &str| Err(refusal(RuleId::Shape, Some(why)));
    let pointer = match (path, step_id) {
        (Some("" | "/"), None) => return Ok(replacement),
        (Some(path), None) => path.to_owned(),
        (None, Some(id)) => {
            let steps = previous.get("steps").and_then(Value::as_array);
            let mut steps = steps.into_iter().flatten();
            let has_the_id = |step: &Value| step.get("id").and_then(Value::as_str) == Some(id);
            let Some(nth) = steps.position(has_the_id) else {
                return refuse(&format!("step `{id}` not found in previous submission"));
            };
            format!("/steps/{nth}")
        }
        _ => {
            return refuse("pass either `path` (JSON Pointer) or `step_id` to `patch_submission`");
        }
    };
    // Claude Code sends as a text the `null` of a parameter that has no type of its own.
    let replacement = if replacement == "null" {
        Value::Null
    } else {
        replacement
    };
    let mut updated = previous.clone();
    match put(&mut updated, &pointer, replacement) {
        Some(()) => Ok(updated),
        None => refuse(&format!(
            "JSON Pointer `{pointer}` not found in previous submission"
        )),
    }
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

/// A step that waits, maybe through others, for one that waits for it, and that other one.
fn closes_a_circle<'a>(
    waits_for: &BTreeMap<&'a TaskId, BTreeSet<&'a TaskId>>,
) -> Option<(&'a TaskId, &'a TaskId)> {
    fn follow<'a>(
        step: &'a TaskId,
        waits_for: &BTreeMap<&'a TaskId, BTreeSet<&'a TaskId>>,
        on_the_way: &mut BTreeSet<&'a TaskId>,
        done: &mut BTreeSet<&'a TaskId>,
    ) -> Option<(&'a TaskId, &'a TaskId)> {
        on_the_way.insert(step);
        for other in waits_for.get(step).into_iter().flatten() {
            if on_the_way.contains(other) {
                return Some((step, other));
            }
            if !done.contains(other) {
                if let Some(circle) = follow(other, waits_for, on_the_way, done) {
                    return Some(circle);
                }
            }
        }
        on_the_way.remove(step);
        done.insert(step);
        None
    }

    let mut done = BTreeSet::new();
    waits_for.keys().find_map(|step| {
        if done.contains(step) {
            return None;
        }
        follow(step, waits_for, &mut BTreeSet::new(), &mut done)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use yunta_domain::config::Config;
    use yunta_testkit::plans;

    /// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/tools/session_handler.rs`
    /// What a run that takes `plan` where it `goes` answers: the judges that a person has to agree
    /// to, or all that is wrong.
    fn judged(
        plan: &PlanDocument,
        goes: PlanGoes,
        config: &RunConfig,
        accepted_spec: Option<&SpecDocument>,
    ) -> Result<Vec<String>, ToolRefusal> {
        let asked = PlanAsked {
            tree: Path::new("/"),
            config,
            goes,
            accepted_spec,
            allows_protected_proposal: &[],
        };
        let mut wrong = Mistakes::default();
        let judges = asked.find(plan, &json!(plan), &mut wrong);
        wrong.refuse().map(|()| judges)
    }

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

    /// Nothing here runs what somebody else does, so a plan of nothing else owes no proofs at all.
    #[test]
    fn a_step_somebody_else_does_takes_no_proof() {
        let mut plan = plans::parser();
        let mut spec = SpecDocument::example();
        validate_spec_against_plan(&spec, &plan).unwrap();
        plan.steps.truncate(1);
        plan.steps[0].who = Some("Ana".to_owned());
        let refusal = validate_spec_against_plan(&spec, &plan).unwrap_err();
        assert_eq!(refusal.rule, RuleId::SpecCoversPlan);
        assert!(
            refusal.why.contains("somebody else does step"),
            "{refusal:?}"
        );

        spec.tasks.clear();
        validate_spec_against_plan(&spec, &plan).unwrap();
        plan.steps[0].who = None;
        let refusal = validate_spec_against_plan(&spec, &plan).unwrap_err();
        assert_eq!(refusal.rule, RuleId::Shape);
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
            let judged = judged(plan, PlanGoes::StepByStep, &RunConfig::default(), None);
            judged.map(drop).map_err(|err| err.rule)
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

    /// `parser` with `edit` made to it as JSON.
    fn parser_with(edit: impl FnOnce(&mut Value)) -> PlanDocument {
        let mut plan = json!(plans::parser());
        edit(&mut plan);
        serde_json::from_value(plan).unwrap()
    }

    /// Each rule of a plan that the run builds, at the pointer its author mends.
    #[test]
    fn a_plan_the_run_builds_breaks_each_rule_at_its_pointer() {
        let config = RunConfig::default();
        let built = |plan: &PlanDocument, spec| judged(plan, PlanGoes::StepByStep, &config, spec);
        assert_eq!(built(&plans::parser(), None), Ok(vec![]));

        let more = |plan: &mut Value, list: &str, value: Value| {
            let list = plan["steps"][0][list].as_array_mut().unwrap();
            list.push(value);
        };
        let mut spec = SpecDocument::example();
        spec.tasks.values_mut().next().unwrap().files[0].path = "./tests/parse.rs".into();
        let changes_a_proof = parser_with(|plan| {
            more(
                plan,
                "changes",
                json!({ "at": "tests//./parse.rs", "what": "Say it" }),
            );
        });
        let waits_for_itself = parser_with(|plan| {
            plan["steps"][0]["depends_on"] = json!([plan["steps"][0]["id"]]);
        });
        let circle = parser_with(|plan| {
            let mut other = plan["steps"][0].clone();
            other["id"] = json!("other");
            other["changes"] = json!([]);
            other["depends_on"] = json!([plan["steps"][0]["id"]]);
            plan["steps"].as_array_mut().unwrap().push(other);
            plan["steps"][0]["depends_on"] = json!(["other"]);
        });
        let only_guards =
            parser_with(|plan| plan["steps"][0]["criteria"][0]["guard"] = json!(true));
        let nobody_owns = parser_with(|plan| plan["shapes"][0]["owner"] = json!("nobody"));
        let unknown = parser_with(|plan| plan["steps"][0]["uses"] = json!(["Unknown"]));
        for (plan, rule, at) in [
            (
                changes_a_proof,
                RuleId::PlanAgainstSpec,
                "/steps/0/changes/1/at",
            ),
            (
                waits_for_itself,
                RuleId::DependsAcyclic,
                "/steps/0/depends_on/0",
            ),
            (circle, RuleId::DependsAcyclic, "/steps/1/depends_on"),
            (only_guards, RuleId::UnprovenDeclared, "/steps/0/unproven"),
            (nobody_owns, RuleId::ShapesOwned, "/shapes/0/owner"),
            (unknown, RuleId::ShapesOwned, "/steps/0/uses/0"),
        ] {
            let refused = built(&plan, Some(&spec)).unwrap_err();
            assert_eq!(refused.rule, rule, "{at}: {}", refused.why);
            assert!(
                refused.why.starts_with(&format!("{at}: ")),
                "{}",
                refused.why
            );
            assert_eq!(refused.why.lines().count(), 1, "{}", refused.why);
        }
    }

    /// A plan opens to its steps what it names, where an agent of the run builds it.
    ///
    /// Reached by: `crates/domain/src/protected.rs`, `crates/domain/src/config.rs`
    #[test]
    fn a_plan_names_nothing_that_nobody_can_say_yes_to() {
        let mut config = RunConfig::default();
        config.permissions.paths_deny = vec!["ops/prod/**".to_owned()];
        config.permissions.org_paths_deny = vec!["secrets/**".to_owned()];
        config.judges = vec!["scripts/judge.sh".to_owned()];
        let names = |list: &str, place: &str| {
            parser_with(|plan| {
                let named = match list {
                    "scope" => json!(place),
                    _ => json!({ "at": place, "what": "Say it" }),
                };
                plan["steps"][0][list].as_array_mut().unwrap().push(named);
            })
        };
        for (list, field) in [
            ("scope", "/steps/0/scope/2"),
            ("changes", "/steps/0/changes/1/at"),
        ] {
            for closed in [
                "AGENTS.md",
                "docs/AGENTS.md/",
                ".yunta/config.yaml",
                "secrets/key.env",
                "ops/prod/",
                "../other",
            ] {
                let plan = names(list, closed);
                for goes in [PlanGoes::StepByStep, PlanGoes::ToOneAgent] {
                    let refused = judged(&plan, goes, &config, None).unwrap_err();
                    assert_eq!(refused.rule, RuleId::ScopeAllowed, "{closed}");
                    assert!(
                        refused.why.starts_with(&format!("{field}: ")),
                        "{}",
                        refused.why
                    );
                    assert_eq!(refused.why.lines().count(), 1, "{}", refused.why);
                }
            }
            let judge = names(list, "./scripts/judge.sh");
            let judges = judged(&judge, PlanGoes::StepByStep, &config, None);
            assert_eq!(judges, Ok(vec!["scripts/judge.sh".to_owned()]));
        }

        let to_read = names("changes", "AGENTS.md");
        assert_eq!(
            judged(&to_read, PlanGoes::Nowhere, &config, None),
            Ok(vec![])
        );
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
            "/steps/00",
            "/steps/+0",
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
    fn a_patch_adds_at_the_end_of_a_list_and_takes_out_what_is_null() {
        let base = serde_json::to_value(plans::parser()).unwrap();
        let patch = |path, value| apply_submission_patch(&base, Some(path), None, value).unwrap();

        let more = json!({ "gone": "retry_old", "in": "src", "proves": "The old one is gone" });
        let patched = patch("/steps/0/criteria/-", more.clone());
        let had = base["steps"][0]["criteria"].as_array().unwrap();
        let has = patched["steps"][0]["criteria"].as_array().unwrap();
        assert_eq!(has.split_last().unwrap(), (&more, had.as_slice()));

        let patched = patch("/steps/0/criteria/0", json!(null));
        assert_eq!(patched["steps"][0]["criteria"], json!(had[1..]));
        for nothing in [json!(null), json!("null")] {
            assert_eq!(patch("/limits", nothing).get("limits"), None);
        }
        let id = base["steps"][0]["id"].as_str();
        let patched = apply_submission_patch(&base, None, id, json!(null)).unwrap();
        let steps = base["steps"].as_array().unwrap();
        assert_eq!(patched["steps"], json!(steps[1..]));

        for nowhere in [
            "/steps/99",
            "/steps/-1",
            "/steps/00",
            "/steps/-",
            "/claim/0",
        ] {
            let refused = apply_submission_patch(&base, Some(nowhere), None, json!(null));
            assert_eq!(refused.unwrap_err().rule, RuleId::Shape, "{nowhere}");
        }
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
        let mut wrong = Mistakes::default();
        find_outside_the_tests(AdoptionLevel::ReproOnly, &bad_plan, &cfg.run, &mut wrong);
        let err = wrong.refuse().unwrap_err();
        assert_eq!(err.rule, RuleId::ScopeAllowed);
        assert!(err.why.starts_with("/steps/0/scope/0: "), "{}", err.why);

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
