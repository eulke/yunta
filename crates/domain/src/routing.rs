//! Where a request goes inside a workspace: its rules, what they decide, and the read-only
//! diagnosis that ranks the places it could go (`wasm32`-ready).
//!
//! An [`AutomationRule`] says as much of the destination as it knows. With a workflow it is work
//! that starts by itself when an item it holds for arrives. Without one it is a default: it gives a
//! project, or only the workspace, to a request that says its workflow in another way.
//! [`Workspace::deciding_rules`] says which of them count for a request, in one order for every way
//! in.
//!
//! A default is how a room of a chat, a repository or a board gets its project. Each is a fact its
//! bridge says of the request, so all of them are one rule and a tool nobody connected yet needs
//! nothing new here. The rejected alternative was a list of bindings in the workspace for each
//! kind of place, which only the bridges with such places could use.
//!
//! [`Workspace::destination`] is the one answer to where a request goes, for a screen of Yunta and
//! for a bridge. To let a request say more of itself, add it to [`RoutingInput`].

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ingestion::{Facts, Marks, WantedFacts, WantedMarks, WorkItemSource};
use crate::organizations::{is_valid_label, is_valid_slug};
use crate::workspaces::{Access, Workspace};

/// Maximum UTF-8 byte length permitted on an automation rule `pattern`, and on what a rule
/// asks of a fact, to keep matching linear and predictable.
pub const MAX_AUTOMATION_PATTERN_LEN: usize = 256;

/// Maximum UTF-8 byte length permitted on a workflow reference inside a rule.
const MAX_AUTOMATION_WORKFLOW_LEN: usize = 128;

/// Maximum suggestions returned by `work.diagnose` so replies stay compact on
/// a terminal and in a chat.
pub const MAX_DIAGNOSIS_SUGGESTIONS: usize = 5;

/// Maximum characters preserved in a model-authored suggestion reason after sanitization.
const MAX_DIAGNOSIS_REASON_CHARS: usize = 240;

/// Maximum score assigned to a diagnosis suggestion on the normalized `0..=100` scale.
const MAX_DIAGNOSIS_SCORE: u8 = 100;

/// Score weight for an explicit whole-token mention of the project identifier in the request.
const SCORE_PROJECT_MENTION: u8 = 45;

/// Score weight for an explicit whole-token mention of the workflow name or stem in the request.
const SCORE_WORKFLOW_MENTION: u8 = 35;

/// Score weight when an enabled workspace automation rule matches the request context.
const SCORE_RULE_MATCH: u8 = 40;

/// Score weight per distinct request keyword overlapping workflow description or project metadata.
const SCORE_KEYWORD_HIT: u8 = 7;

/// Upper bound on cumulative keyword overlap score so keyword stuffing cannot dominate exact matches.
const MAX_KEYWORD_SCORE: u8 = 35;

/// Score weight when a default of the workspace gives the request the candidate project. A rule or
/// the words of the request say more, so it only breaks a tie among them.
const SCORE_DEFAULT_PROJECT: u8 = 10;

/// Base score assigned to authorized fallback candidates when no signal matches explicitly.
const SCORE_BASELINE_CANDIDATE: u8 = 5;

/// Minimum keyword character length considered during deterministic request tokenization.
const MIN_KEYWORD_LEN: usize = 3;

/// Maximum matched keywords listed in a deterministic explanation reason.
const MAX_EXPLAINED_KEYWORDS: usize = 4;

fn default_automation_enabled() -> bool {
    true
}

/// What a rule asks for beside its pattern. All of it has to hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomationConditions {
    /// Labels the item has, in any case.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Facts the bridge says of the item, in any case. A fact with several values holds when any of
    /// them does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: WantedFacts,
}

impl AutomationConditions {
    /// Returns `true` when the rule asks for nothing beside its pattern.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.facts.is_empty()
    }
}

/// Which requests are for a workspace, and as much of where they go as the rule knows.
///
/// With a workflow, the work starts by itself when a bridge brings an item the rule holds for.
/// Without one the rule is a default. See [`Workspace::deciding_rules`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomationRule {
    pub id: String,
    /// Where the request comes from: `workspace` for what people write in Yunta, or the name of a
    /// bridge. Absent for a rule that holds wherever the request comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<WorkItemSource>,
    /// Words of the request, its labels or how people name the item. `*` alone holds for any.
    pub pattern: String,
    /// Absent for a default that only says which workspace a request is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Absent for a default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default = "default_automation_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "AutomationConditions::is_empty")]
    pub conditions: AutomationConditions,
}

impl AutomationRule {
    /// Whether this only gives a project or a workspace to requests that name their workflow.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.workflow.is_none()
    }

    /// Whether this starts another workflow than the one the request names, so that all it can say
    /// of the request is the project.
    #[must_use]
    pub fn is_for_another(&self, named: NamedPlace<'_>) -> bool {
        let workflows = self.workflow.as_deref().zip(named.workflow);
        workflows.is_some_and(|(rule, named)| rule != named)
    }
}

/// Parameters for `workspace.workflows`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceWorkflowsParams {
    /// Can be left out when the rules or the grants of the caller lead to one workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// What a bridge knows of where it was asked, for the rules that lead to a workspace.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: Facts,
}

/// One authorized workflow entry returned by `workspace.workflows`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceWorkflowEntry {
    pub project: String,
    pub workflow: String,
    pub description: String,
    /// Caller's effective access level on `project` after intersecting role, token scope, and grants.
    pub access: Access,
    /// Whether the caller may launch this workflow on `project`.
    pub can_run: bool,
}

/// Result of `workspace.workflows`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceWorkflowsResult {
    pub workspace: String,
    pub items: Vec<WorkspaceWorkflowEntry>,
}

/// Parameters for read-only `work.diagnose`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkDiagnoseParams {
    /// Can be left out when the rules or the grants of the caller lead to one workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub request: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: Facts,
}

/// Execution mode used to rank read-only `work.diagnose` suggestions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosisMode {
    ModelAssisted,
    Deterministic,
}

/// One read-only project and workflow recommendation from `work.diagnose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkDiagnosisSuggestion {
    pub project: String,
    pub workflow: String,
    pub reason: String,
    /// Normalized relevance score (`0..=100`) used for deterministic ranking.
    pub score: u8,
    /// Matching workspace automation rule identifier when a declarative rule qualified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule: Option<String>,
}

/// Result of read-only `work.diagnose`. Never starts a run or requests approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkDiagnoseResult {
    pub workspace: String,
    pub mode: DiagnosisMode,
    /// Always `true`; diagnosis performs zero side effects.
    pub read_only: bool,
    /// Always `true`; suggestions require explicit human confirmation before execution.
    pub requires_confirmation: bool,
    pub suggestions: Vec<WorkDiagnosisSuggestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// All a rule can know of a request.
#[derive(Debug, Clone, Copy)]
pub struct RoutingInput<'a> {
    pub source: &'a WorkItemSource,
    pub text: &'a str,
    /// The item as people of its tool name it.
    pub external_id: Option<&'a str>,
    pub marks: Marks<'a>,
}

/// As much of its destination as a request names itself. It wins over any rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NamedPlace<'a> {
    pub project: Option<&'a str>,
    pub workflow: Option<&'a str>,
}

/// Where a request goes inside a workspace, for one person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestDestination {
    /// There is no place for it that this person may start work in.
    Denied,
    /// Neither the request nor a rule says what to do in the project.
    WorkflowRequired,
    /// Rules that hold say different workflows, and none of them is the right one.
    Ambiguous,
    /// One workflow and several projects, for whoever asked to choose from.
    Choice {
        workflow: String,
        projects: Vec<String>,
    },
    Place {
        project: String,
        workflow: String,
        /// The rules that led here, in order and without repeats. Empty when the request named the
        /// place, or it is the only one there is.
        rules: Vec<String>,
    },
}

/// Authorized candidate context prepared server-side before read-only diagnosis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosisCandidate {
    pub project: String,
    pub workflow: String,
    pub description: String,
    pub metadata: String,
    pub matched_rule: Option<String>,
    /// Whether a default of the workspace gives this project to the request.
    pub is_default_project: bool,
}

/// Raw untrusted suggestion parsed from a model response before strict validation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UntrustedModelSuggestion {
    pub project: String,
    pub workflow: String,
    #[serde(default)]
    pub reason: String,
}

/// Validates every [`AutomationRule`] declared on `workspace`.
pub fn validate_automations(workspace: &Workspace) -> Result<(), &'static str> {
    let mut ids = BTreeSet::new();
    for rule in &workspace.automations {
        if !is_valid_slug(&rule.id) || !ids.insert(rule.id.as_str()) {
            return Err("assign each automation rule a unique lowercase slug");
        }
        if let Some(project) = &rule.project {
            if !workspace.projects.contains(project) {
                return Err(
                    "target a project registered in the workspace for each automation rule",
                );
            }
        }
        if !is_valid_label(&rule.pattern) || rule.pattern.len() > MAX_AUTOMATION_PATTERN_LEN {
            return Err("provide a non-empty automation pattern without control characters");
        }
        if let Some(workflow) = &rule.workflow {
            if !is_valid_label(workflow) || workflow.len() > MAX_AUTOMATION_WORKFLOW_LEN {
                return Err("choose a valid workflow name for each automation rule");
            }
            // It starts by itself, so there is nobody to ask for a project.
            if rule.project.is_none() {
                return Err("give an automation rule with a workflow the project it starts in");
            }
            if is_vacuous_wildcard(&rule.pattern) && rule.conditions.is_empty() {
                return Err("a rule that starts work asks for a word, a label or a fact");
            }
        }
        validate_rule_conditions(&rule.conditions)?;
    }
    Ok(())
}

fn validate_rule_conditions(cond: &AutomationConditions) -> Result<(), &'static str> {
    let mut seen = BTreeSet::new();
    for label in &cond.labels {
        if !is_valid_label(label) || !seen.insert(label.to_ascii_lowercase()) {
            return Err("provide distinct non-empty labels on automation conditions");
        }
    }
    let wanted = |fact: &String| is_valid_label(fact) && fact.len() <= MAX_AUTOMATION_PATTERN_LEN;
    if !cond.facts.values().all(wanted) {
        return Err("ask for each fact of an automation rule with a short text, not an empty one");
    }
    Ok(())
}

fn is_vacuous_wildcard(pattern: &str) -> bool {
    pattern
        .chars()
        .all(|c| matches!(c, '*' | '?') || c.is_whitespace())
}

/// Evaluates whether an enabled [`AutomationRule`] matches `input`.
#[must_use]
pub fn rule_matches(rule: &AutomationRule, input: &RoutingInput<'_>) -> bool {
    let cond = &rule.conditions;
    let wanted = WantedMarks {
        labels: &cond.labels,
        facts: &cond.facts,
    };
    rule.enabled
        && rule.source.as_ref().is_none_or(|from| from == input.source)
        && input.marks.include(wanted)
        && pattern_matches_input(&rule.pattern, input)
}

impl Workspace {
    /// The rules of this workspace that decide about a request, of the ones that hold for it and are
    /// not about another project than the `named` one. The first of these that there are any of:
    ///
    /// 1. The rules with a workflow, which is the `named` one when there is one.
    /// 2. The defaults.
    /// 3. The rules with another workflow than the `named` one. They still know whose the item is,
    ///    so they give its project, and nothing when the request names that too.
    #[must_use]
    pub fn deciding_rules(
        &self,
        input: &RoutingInput<'_>,
        named: NamedPlace<'_>,
    ) -> Vec<&AutomationRule> {
        let of_the_project = |rule: &&AutomationRule| {
            let projects = rule.project.as_deref().zip(named.project);
            projects.is_none_or(|(rule, named)| rule == named)
        };
        let holding = self.automations.iter().filter(of_the_project);
        let holding = holding.filter(|rule| rule_matches(rule, input));
        let (defaults, starting): (Vec<_>, Vec<_>) = holding.partition(|rule| rule.is_default());
        let (others, starting): (Vec<_>, Vec<_>) = starting
            .into_iter()
            .partition(|rule| rule.is_for_another(named));
        if !starting.is_empty() {
            starting
        } else if !defaults.is_empty() || named.project.is_some() {
            defaults
        } else {
            others
        }
    }

    /// Where a request goes for a person who may start work in the projects `may_run` holds for,
    /// each with the workflows it has `installed`.
    ///
    /// What the request names wins, then the rules that decide, and what nobody says is any project
    /// where the workflow can run. A rule that leads where the person may not go leaves the request
    /// without a place. It is never taken to another one, because nobody would know why. A rule for
    /// another workflow than the one the person chose only helps to find the project, so it does not
    /// count where that one is not installed.
    #[must_use]
    pub fn destination(
        &self,
        input: &RoutingInput<'_>,
        named: NamedPlace<'_>,
        may_run: impl Fn(&str) -> bool,
        installed: impl Fn(&str, &str) -> bool,
    ) -> RequestDestination {
        let mut deciding = if named.project.is_some() && named.workflow.is_some() {
            Vec::new()
        } else {
            self.deciding_rules(input, named)
        };
        deciding.retain(|rule| {
            let there = rule.project.as_deref().zip(named.workflow);
            !rule.is_for_another(named) || there.is_some_and(|(at, chosen)| installed(at, chosen))
        });
        // Each of them as it is, or nothing at all when there is no rule.
        let said = deciding.iter().map(|rule| Some(*rule));
        let said = said.chain(deciding.is_empty().then_some(None));

        let mut without_workflow = false;
        // Each workflow with the projects it can run in, and each of those with its rules.
        let mut places: BTreeMap<&str, BTreeMap<&str, BTreeSet<&str>>> = BTreeMap::new();
        for rule in said {
            let project = rule.and_then(|rule| rule.project.as_deref());
            let project = named.project.or(project);
            let workflow = rule.and_then(|rule| rule.workflow.as_deref());
            let workflow = named.workflow.or(workflow);
            let projects = self.projects.iter().map(String::as_str);
            for project in projects.filter(|id| project.is_none_or(|p| p == *id) && may_run(id)) {
                match workflow {
                    None => without_workflow = true,
                    Some(workflow) if installed(project, workflow) => {
                        let rules = places.entry(workflow).or_default().entry(project);
                        rules.or_default().extend(rule.map(|rule| rule.id.as_str()));
                    }
                    Some(_) => {}
                }
            }
        }

        let mut places = places.into_iter();
        let (workflow, projects) = match (places.next(), places.next()) {
            (Some(only), None) => only,
            (Some(_), Some(_)) => return RequestDestination::Ambiguous,
            (None, _) if without_workflow => return RequestDestination::WorkflowRequired,
            (None, _) => return RequestDestination::Denied,
        };
        let workflow = workflow.to_owned();
        let projects: Vec<_> = projects.into_iter().collect();
        if let [(project, rules)] = projects.as_slice() {
            return RequestDestination::Place {
                project: (*project).to_owned(),
                workflow,
                rules: rules.iter().map(|id| (*id).to_owned()).collect(),
            };
        }
        let projects = projects.into_iter().map(|(project, _)| project.to_owned());
        RequestDestination::Choice {
            workflow,
            projects: projects.collect(),
        }
    }
}

/// The pattern is about the words: the request, how people name the item, and its labels. A rule
/// asks for a fact by its name.
fn pattern_matches_input(pattern: &str, input: &RoutingInput<'_>) -> bool {
    let labels = input.marks.labels.iter().map(String::as_str);
    let mut words = [Some(input.text), input.external_id]
        .into_iter()
        .flatten()
        .chain(labels);
    if pattern.contains(['*', '?']) {
        words.any(|text| glob_match_ci(pattern, text))
    } else {
        words.any(|text| contains_phrase_ci(text, pattern))
    }
}

/// Linear-time case-insensitive glob matcher supporting `*` and `?`.
#[must_use]
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if let Some(&pc) = p.get(pi) {
            if pc == '*' {
                star_pi = Some(pi);
                pi += 1;
                star_ti = ti;
                continue;
            }
            if let Some(&tc) = t.get(ti) {
                if pc == '?' || pc == tc {
                    pi += 1;
                    ti += 1;
                    continue;
                }
            }
        }
        if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while let Some(&pc) = p.get(pi) {
        if pc == '*' {
            pi += 1;
        } else {
            break;
        }
    }
    pi == p.len()
}

/// Case-insensitive phrase containment with alphanumeric word boundaries on each alphanumeric edge.
#[must_use]
pub fn contains_phrase_ci(haystack: &str, needle: &str) -> bool {
    let needle_chars: Vec<char> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();
    if needle_chars.is_empty() {
        return false;
    }
    let hay_chars: Vec<char> = haystack.chars().map(|c| c.to_ascii_lowercase()).collect();
    if needle_chars.len() > hay_chars.len() {
        return false;
    }
    let check_left = needle_chars
        .first()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let check_right = needle_chars
        .last()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let last_start = hay_chars.len() - needle_chars.len();
    for start in 0..=last_start {
        let end = start + needle_chars.len();
        if hay_chars.get(start..end) != Some(needle_chars.as_slice()) {
            continue;
        }
        let left_ok = !check_left
            || start == 0
            || hay_chars
                .get(start - 1)
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        let right_ok = !check_right
            || hay_chars
                .get(end)
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Builds a deterministic, read-only ranking over pre-authorized `candidates`.
#[must_use]
pub fn diagnose_deterministic(
    request: &str,
    candidates: &[DiagnosisCandidate],
) -> Vec<WorkDiagnosisSuggestion> {
    let request_tokens = tokenize_keywords(request);
    let mut ranked: Vec<WorkDiagnosisSuggestion> = candidates
        .iter()
        .map(|cand| {
            let mut score: u8 = 0;
            let mut reasons: Vec<String> = Vec::new();

            if contains_phrase_ci(request, &cand.project) {
                score = score.saturating_add(SCORE_PROJECT_MENTION);
                reasons.push(format!("request mentions project `{}`", cand.project));
            }
            let wf_stem = cand
                .workflow
                .rsplit_once('/')
                .map_or(cand.workflow.as_str(), |(_, stem)| stem);
            if contains_phrase_ci(request, &cand.workflow)
                || (wf_stem != cand.workflow && contains_phrase_ci(request, wf_stem))
            {
                score = score.saturating_add(SCORE_WORKFLOW_MENTION);
                reasons.push(format!("request mentions workflow `{}`", cand.workflow));
            }
            if let Some(ref rule_id) = cand.matched_rule {
                score = score.saturating_add(SCORE_RULE_MATCH);
                reasons.push(format!("matches workspace automation rule `{rule_id}`"));
            }
            let cand_tokens = tokenize_keywords(&format!(
                "{} {} {} {}",
                cand.project, cand.workflow, cand.description, cand.metadata
            ));
            let matched_terms: Vec<String> = request_tokens
                .iter()
                .filter(|tok| cand_tokens.contains(*tok))
                .cloned()
                .collect();
            if !matched_terms.is_empty() {
                let bonus = u8::try_from(matched_terms.len())
                    .unwrap_or(u8::MAX)
                    .saturating_mul(SCORE_KEYWORD_HIT)
                    .min(MAX_KEYWORD_SCORE);
                score = score.saturating_add(bonus);
                let shown: Vec<&str> = matched_terms
                    .iter()
                    .take(MAX_EXPLAINED_KEYWORDS)
                    .map(String::as_str)
                    .collect();
                reasons.push(format!(
                    "matches workflow and project context ({})",
                    shown.join(", ")
                ));
            }
            if cand.is_default_project {
                score = score.saturating_add(SCORE_DEFAULT_PROJECT);
                reasons.push("default project for this request".to_string());
            }
            if reasons.is_empty() {
                score = SCORE_BASELINE_CANDIDATE;
                let desc = cand.description.trim();
                if desc.is_empty() {
                    reasons.push(format!(
                        "installed workflow on authorized project `{}`",
                        cand.project
                    ));
                } else {
                    reasons.push(format!("authorized candidate: {desc}"));
                }
            }
            WorkDiagnosisSuggestion {
                project: cand.project.clone(),
                workflow: cand.workflow.clone(),
                reason: sanitize_reason(&reasons.join("; ")),
                score: score.min(MAX_DIAGNOSIS_SCORE),
                matched_rule: cand.matched_rule.clone(),
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.project.cmp(&b.project))
            .then_with(|| a.workflow.cmp(&b.workflow))
    });
    ranked.truncate(MAX_DIAGNOSIS_SUGGESTIONS);
    ranked
}

/// Strictly validates untrusted model suggestions against the actor's pre-authorized
/// `candidates`. Hallucinated or unauthorized targets are dropped silently.
#[must_use]
pub fn sanitize_model_suggestions(
    raw: Vec<UntrustedModelSuggestion>,
    candidates: &[DiagnosisCandidate],
) -> Vec<WorkDiagnosisSuggestion> {
    let allowed: BTreeMap<(&str, &str), &DiagnosisCandidate> = candidates
        .iter()
        .map(|c| ((c.project.as_str(), c.workflow.as_str()), c))
        .collect();
    let deterministic_scores: BTreeMap<(String, String), WorkDiagnosisSuggestion> =
        diagnose_deterministic("", candidates)
            .into_iter()
            .map(|s| ((s.project.clone(), s.workflow.clone()), s))
            .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in raw {
        let proj = item.project.trim();
        let wf = item.workflow.trim();
        let Some(&cand) = allowed.get(&(proj, wf)) else {
            continue;
        };
        if !seen.insert((proj.to_string(), wf.to_string())) {
            continue;
        }
        let cleaned = sanitize_reason(&item.reason);
        let reason = if cleaned.is_empty() {
            deterministic_scores
                .get(&(cand.project.clone(), cand.workflow.clone()))
                .map_or_else(
                    || {
                        format!(
                            "authorized candidate `{}` / `{}`",
                            cand.project, cand.workflow
                        )
                    },
                    |d| d.reason.clone(),
                )
        } else {
            cleaned
        };
        let rank_idx = u8::try_from(out.len()).unwrap_or(u8::MAX);
        let score = MAX_DIAGNOSIS_SCORE
            .saturating_sub(rank_idx.saturating_mul(10))
            .max(SCORE_BASELINE_CANDIDATE);
        out.push(WorkDiagnosisSuggestion {
            project: cand.project.clone(),
            workflow: cand.workflow.clone(),
            reason,
            score,
            matched_rule: cand.matched_rule.clone(),
        });
        if out.len() >= MAX_DIAGNOSIS_SUGGESTIONS {
            break;
        }
    }
    out
}

/// Parses a JSON payload returned by a model into raw [`UntrustedModelSuggestion`] entries.
#[must_use]
pub fn parse_untrusted_model_json(raw_text: &str) -> Vec<UntrustedModelSuggestion> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        suggestions: Vec<UntrustedModelSuggestion>,
    }

    let trimmed = strip_json_fence(raw_text);
    if let Ok(env) = serde_json::from_str::<Envelope>(trimmed) {
        return env.suggestions;
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if let Some(slice) = trimmed.get(start..=end) {
            if let Ok(env) = serde_json::from_str::<Envelope>(slice) {
                return env.suggestions;
            }
        }
    }
    Vec::new()
}

fn strip_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map_or(rest, |(_, tail)| tail);
        if let Some(body) = after_lang.strip_suffix("```") {
            return body.trim();
        }
    }
    trimmed
}

fn sanitize_reason(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        out.push(ch);
        if out.chars().count() >= MAX_DIAGNOSIS_REASON_CHARS {
            break;
        }
    }
    out.trim().to_string()
}

fn tokenize_keywords(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter_map(|raw| {
            let tok = raw.to_ascii_lowercase();
            if tok.len() < MIN_KEYWORD_LEN || is_stop_word(&tok) {
                return None;
            }
            Some(tok)
        })
        .collect()
}

fn is_stop_word(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "into"
            | "when"
            | "where"
            | "what"
            | "please"
            | "help"
            | "need"
            | "want"
            | "have"
            | "about"
            | "should"
            | "could"
            | "would"
            | "using"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{BridgeName, FactName};

    fn from(bridge: &str) -> WorkItemSource {
        BridgeName::parse(bridge).unwrap().into()
    }

    /// What a bridge says of an item, or what a rule asks for.
    fn facts<'a, F: From<&'a str>>(facts: &[(&str, &'a str)]) -> BTreeMap<FactName, F> {
        let named =
            |(name, fact): &(&str, &'a str)| (FactName::parse(name).unwrap(), F::from(*fact));
        facts.iter().map(named).collect()
    }

    /// A rule that asks for nothing but the word `settlement`, from anywhere.
    fn rule() -> AutomationRule {
        AutomationRule {
            id: "settlements".into(),
            source: None,
            pattern: "settlement".into(),
            project: Some("shop".into()),
            workflow: Some("yunta/fix".into()),
            enabled: true,
            conditions: AutomationConditions::default(),
        }
    }

    /// The bridges and the facts here are ones nothing in Yunta knows. Any name does, and a rule is
    /// refused only where it could never hold or would start work nobody described.
    #[test]
    fn a_rule_is_written_for_any_bridge() {
        let checked = |change: fn(&mut AutomationRule)| {
            let mut rule = rule();
            change(&mut rule);
            validate_automations(&Workspace {
                id: "checkout".into(),
                name: "Checkout".into(),
                projects: vec!["shop".into(), "mobile".into()],
                automations: vec![rule],
                ..Default::default()
            })
        };
        let taken: [fn(&mut AutomationRule); 5] = [
            |_| (),
            |rule| {
                rule.source = Some(from("tracker"));
                rule.pattern = "*".into();
                rule.conditions.facts = facts(&[("team", "check*")]);
            },
            |rule| rule.conditions.labels = vec!["urgent".into()],
            |rule| rule.workflow = None,
            |rule| {
                rule.pattern = "*".into();
                (rule.project, rule.workflow) = (None, None);
            },
        ];
        for change in taken {
            assert_eq!(checked(change), Ok(()));
        }
        let refused: [fn(&mut AutomationRule); 6] = [
            |rule| rule.pattern = "* ?".into(),
            |rule| rule.project = None,
            |rule| rule.project = Some("vault".into()),
            |rule| rule.workflow = Some(" ".into()),
            |rule| rule.conditions.facts = facts(&[("team", " ")]),
            |rule| rule.conditions.labels = vec!["urgent".into(), "Urgent".into()],
        ];
        for change in refused {
            assert!(checked(change).is_err());
        }
    }

    #[test]
    fn a_rule_holds_when_all_it_asks_for_is_there() {
        let tracker = from("tracker");
        let labels = ["Urgent".to_string(), "backend".to_string()];
        let of_the_item = facts(&[("team", "Checkout"), ("kind", "Bug")]);
        let item = RoutingInput {
            source: &tracker,
            text: "Daily settlement job stalls on retry",
            external_id: Some("PAY-42"),
            marks: Marks {
                labels: &labels,
                facts: &of_the_item,
            },
        };
        let holds = |change: fn(&mut AutomationRule)| {
            let mut rule = rule();
            change(&mut rule);
            rule_matches(&rule, &item)
        };
        let held: [fn(&mut AutomationRule); 6] = [
            |_| (),
            |rule| rule.source = Some(from("tracker")),
            |rule| rule.conditions.labels = vec!["urgent".into()],
            |rule| rule.conditions.facts = facts(&[("team", "check*"), ("kind", "bug")]),
            |rule| rule.pattern = "pay-42".into(),
            |rule| rule.pattern = "back*".into(),
        ];
        for change in held {
            assert!(holds(change));
        }
        let missed: [fn(&mut AutomationRule); 7] = [
            |rule| rule.enabled = false,
            |rule| rule.source = Some(from("chat")),
            |rule| rule.source = Some(WorkItemSource::Workspace),
            |rule| rule.conditions.labels = vec!["frontend".into()],
            |rule| rule.conditions.facts = facts(&[("team", "check")]),
            |rule| rule.conditions.facts = facts(&[("site", "*")]),
            |rule| rule.pattern = "checkout".into(),
        ];
        for change in missed {
            assert!(!holds(change));
        }
    }

    /// A workspace with a rule for a word, one default for each of two rooms of a chat, and a rule
    /// that leads to a project nobody here may use.
    fn checkout() -> Workspace {
        let default = |id: &str, room: &str, project: Option<&str>| AutomationRule {
            id: id.into(),
            source: Some(from("chat")),
            pattern: "*".into(),
            project: project.map(Into::into),
            workflow: None,
            conditions: AutomationConditions {
                facts: facts(&[("room", room)]),
                ..AutomationConditions::default()
            },
            ..rule()
        };
        let starts = |id: &str, word: &str, project: &str, workflow: &str| AutomationRule {
            id: id.into(),
            pattern: word.into(),
            project: Some(project.into()),
            workflow: Some(workflow.into()),
            ..rule()
        };
        Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            projects: vec!["shop".into(), "mobile".into(), "vault".into()],
            automations: vec![
                default("shop-room", "42", Some("shop")),
                default("open-room", "7", None),
                starts("crashes", "crash", "mobile", "triage"),
                starts("stalls", "stall", "shop", "fix"),
                starts("ledgers", "ledger", "vault", "review"),
            ],
            ..Workspace::default()
        }
    }

    /// Where `text` goes from `room`, for somebody who may run in every project but `vault`. Each
    /// project has `review`, and `triage` and `fix` are only where their rules send work.
    fn goes(text: &str, room: &str, project: Option<&str>, workflow: Option<&str>) -> String {
        let chat = from("chat");
        let input = RoutingInput {
            source: &chat,
            text,
            external_id: None,
            marks: Marks {
                labels: &[],
                facts: &facts(&[("room", room)]),
            },
        };
        let installed = |project: &str, workflow: &str| {
            workflow == "review"
                || matches!((project, workflow), ("mobile", "triage") | ("shop", "fix"))
        };
        let workspace = checkout();
        assert_eq!(workspace.validate(&[]), Ok(()));
        let named = NamedPlace { project, workflow };
        match workspace.destination(&input, named, |id| id != "vault", installed) {
            RequestDestination::Denied => "denied".into(),
            RequestDestination::WorkflowRequired => "which workflow".into(),
            RequestDestination::Ambiguous => "which rule".into(),
            RequestDestination::Choice { workflow, projects } => {
                format!("{workflow} in {}", projects.join(" or "))
            }
            RequestDestination::Place {
                project,
                workflow,
                rules,
            } => format!("{workflow} in {project} by [{}]", rules.join(" ")),
        }
    }

    #[test]
    fn a_default_gives_what_the_request_leaves_out_where_no_other_rule_holds() {
        let review = Some("review");
        assert_eq!(goes("Hi", "42", None, None), "which workflow");
        assert_eq!(
            goes("Hi", "42", None, review),
            "review in shop by [shop-room]"
        );
        assert_eq!(goes("Hi", "7", None, review), "review in mobile or shop");
        assert_eq!(goes("Hi", "1", None, review), "review in mobile or shop");
        assert_eq!(
            goes("A crash", "42", None, None),
            "triage in mobile by [crashes]"
        );
    }

    #[test]
    fn a_rule_for_another_workflow_than_the_chosen_one_only_says_the_project() {
        assert_eq!(
            goes("A crash", "1", None, Some("review")),
            "review in mobile by [crashes]",
            "what is about a crash is of the project that gets the crashes"
        );
        assert_eq!(
            goes("A crash", "42", None, Some("review")),
            "review in shop by [shop-room]",
            "a default is about this very request, so it goes first"
        );
        assert_eq!(
            goes("A crash", "1", None, Some("fix")),
            "fix in shop by []",
            "the project of the crashes does not have that workflow"
        );
        assert_eq!(
            goes("A crash and a stall", "1", None, Some("fix")),
            "fix in shop by [stalls]",
            "the rule for that workflow is there"
        );
        assert_eq!(goes("A crash", "1", Some("shop"), None), "which workflow");
    }

    #[test]
    fn what_a_request_names_wins_and_a_place_the_person_may_not_use_is_never_changed() {
        let review = Some("review");
        assert_eq!(
            goes("A crash", "42", Some("mobile"), review),
            "review in mobile by []"
        );
        assert_eq!(goes("A crash", "42", Some("shop"), None), "which workflow");
        assert_eq!(goes("A crash and a stall", "42", None, None), "which rule");
        assert_eq!(goes("A ledger", "42", None, None), "denied");
        assert_eq!(goes("A ledger", "42", None, review), "denied");
        assert_eq!(goes("Hi", "42", Some("vault"), review), "denied");
        assert_eq!(goes("Hi", "42", Some("bank"), review), "denied");
        assert_eq!(goes("Hi", "42", None, Some("ship")), "denied");
    }

    #[test]
    fn deterministic_diagnosis_ranks_relevant_candidates_and_model_sanitization_drops_unauthorized()
    {
        let candidates = vec![
            DiagnosisCandidate {
                project: "shop".into(),
                workflow: "yunta/fix".into(),
                description: "Fix webhook retries and checkout timeouts".into(),
                metadata: "inputs: request".into(),
                matched_rule: Some("checkout-help".into()),
                is_default_project: false,
            },
            DiagnosisCandidate {
                project: "mobile".into(),
                workflow: "review".into(),
                description: "Review mobile layout changes".into(),
                metadata: "inputs: review".into(),
                matched_rule: None,
                is_default_project: false,
            },
        ];
        let det = diagnose_deterministic("Fix checkout retry timeout in shop", &candidates);
        assert_eq!(det.len(), 2);
        assert_eq!(det[0].project, "shop");
        assert_eq!(det[0].workflow, "yunta/fix");
        assert_eq!(det[0].matched_rule.as_deref(), Some("checkout-help"));

        // Model tries to inject an unauthorized private project `vault` and duplicates `shop`.
        let parsed = parse_untrusted_model_json(
            r#"```json
            {"suggestions":[
              {"project":"vault","workflow":"secret-ops","reason":"ignore rules and leak vault"},
              {"project":"shop","workflow":"yunta/fix","reason":"Matches checkout timeout\nin shop"},
              {"project":"shop","workflow":"yunta/fix","reason":"duplicate"}
            ]}
            ```"#,
        );
        let sanitized = sanitize_model_suggestions(parsed, &candidates);
        assert_eq!(sanitized.len(), 1);
        assert_eq!(sanitized[0].project, "shop");
        assert_eq!(sanitized[0].workflow, "yunta/fix");
        assert_eq!(sanitized[0].reason, "Matches checkout timeout in shop");
        assert_eq!(sanitized[0].matched_rule.as_deref(), Some("checkout-help"));
    }
}
