//! Declarative workspace automation rules, pure routing matchers, workflow
//! catalog views, deterministic read-only diagnosis, and untrusted model
//! suggestion validation (`wasm32`-ready).

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ingestion::{WorkItemEnvelope, WorkItemSource};
use crate::organizations::{is_valid_label, is_valid_slug};
use crate::ticket::GitHubTicket;
use crate::workspaces::{Access, SlackOrigin, Workspace};

/// Maximum UTF-8 byte length permitted on an automation rule `pattern` to keep
/// matching linear and predictable across bridges.
pub const MAX_AUTOMATION_PATTERN_LEN: usize = 256;

/// Maximum UTF-8 byte length permitted on a workflow reference inside a rule.
const MAX_AUTOMATION_WORKFLOW_LEN: usize = 128;

/// Maximum suggestions returned by `work.diagnose` so replies stay compact on
/// CLI and private Slack surfaces.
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

/// Score weight when the candidate project is the bound Slack channel default.
const SCORE_CHANNEL_DEFAULT: u8 = 10;

/// Base score assigned to authorized fallback candidates when no signal matches explicitly.
const SCORE_BASELINE_CANDIDATE: u8 = 5;

/// Minimum keyword character length considered during deterministic request tokenization.
const MIN_KEYWORD_LEN: usize = 3;

/// Maximum matched keywords listed in a deterministic explanation reason.
const MAX_EXPLAINED_KEYWORDS: usize = 4;

fn default_automation_enabled() -> bool {
    true
}

/// Origin system accepted by workspace automation and routing rules.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AutomationSource {
    Slack,
    Github,
    Jira,
}

impl AutomationSource {
    /// Canonical lowercase label matching wire serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slack => "slack",
            Self::Github => "github",
            Self::Jira => "jira",
        }
    }

    /// Maps an ingestion [`WorkItemSource`] to its corresponding [`AutomationSource`].
    #[must_use]
    pub const fn from_work_item_source(source: WorkItemSource) -> Option<Self> {
        match source {
            WorkItemSource::Slack => Some(Self::Slack),
            WorkItemSource::Github => Some(Self::Github),
            WorkItemSource::Jira => Some(Self::Jira),
            _ => None,
        }
    }
}

/// Explicit source-validated conditions narrowing when an [`AutomationRule`] matches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomationConditions {
    /// Bound Slack channel identifier (valid only for `source == slack`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// GitHub `owner/repo` slug (valid only for `source == github`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Jira issue key prefix such as `PAY-` or `PAY` (valid only for `source == jira`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_key_prefix: Option<String>,
    /// Jira site identifier matching `jira:<site_id>:` fingerprints (valid only for `source == jira`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_id: Option<String>,
    /// Required issue labels; every listed label must match case-insensitively (`github` or `jira`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Required issue type such as `Bug` or `Issue` (`github` or `jira`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
}

impl AutomationConditions {
    /// Returns `true` when no explicit condition fields are populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.channel_id.is_none()
            && self.repository.is_none()
            && self.issue_key_prefix.is_none()
            && self.site_id.is_none()
            && self.labels.is_empty()
            && self.issue_type.is_none()
    }

    /// Returns `true` when at least one explicit scoping condition constrains this rule.
    #[must_use]
    pub fn has_explicit_scope(&self) -> bool {
        !self.is_empty()
    }
}

/// Declarative workspace routing and automation rule connecting an origin trigger
/// and explicit conditions to a workspace project and installed workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomationRule {
    pub id: String,
    pub source: AutomationSource,
    pub pattern: String,
    pub project: String,
    pub workflow: String,
    #[serde(default = "default_automation_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "AutomationConditions::is_empty")]
    pub conditions: AutomationConditions,
}

/// Parameters for `workspace.workflows`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceWorkflowsParams {
    /// Target workspace identifier; optional for signed Slack relay calls bound to one channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Optional signed Slack origin when invoked by a `bridge_relay` service token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackOrigin>,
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
    /// Target workspace identifier; optional for signed Slack relay calls bound to one channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub request: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackOrigin>,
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

/// Normalized inbound context supplied to [`rule_matches`].
#[derive(Debug, Clone, Copy)]
pub struct RoutingInput<'a> {
    pub source: AutomationSource,
    pub text: &'a str,
    pub channel_id: Option<&'a str>,
    pub repository: Option<&'a str>,
    pub issue_key: Option<&'a str>,
    pub site_id: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub labels: &'a [String],
    pub issue_type: Option<&'a str>,
}

/// Authorized candidate context prepared server-side before read-only diagnosis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosisCandidate {
    pub project: String,
    pub workflow: String,
    pub description: String,
    pub metadata: String,
    pub matched_rule: Option<String>,
    pub is_channel_default: bool,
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
        if !workspace.projects.iter().any(|p| p == &rule.project) {
            return Err("target a project registered in the workspace for each automation rule");
        }
        if !is_valid_label(&rule.workflow) || rule.workflow.len() > MAX_AUTOMATION_WORKFLOW_LEN {
            return Err("choose a valid workflow name for each automation rule");
        }
        if !is_valid_label(&rule.pattern) || rule.pattern.len() > MAX_AUTOMATION_PATTERN_LEN {
            return Err("provide a non-empty automation pattern without control characters");
        }
        if is_vacuous_wildcard(&rule.pattern) && !rule.conditions.has_explicit_scope() {
            return Err("wildcard-only automation patterns require explicit source conditions");
        }
        validate_rule_conditions(workspace, rule)?;
    }
    Ok(())
}

fn validate_rule_conditions(
    workspace: &Workspace,
    rule: &AutomationRule,
) -> Result<(), &'static str> {
    let cond = &rule.conditions;
    if let Some(channel_id) = &cond.channel_id {
        if rule.source != AutomationSource::Slack {
            return Err("channel_id condition is only valid on slack automation rules");
        }
        if !is_valid_label(channel_id)
            || !workspace
                .channels
                .iter()
                .any(|c| c.channel_id == *channel_id)
        {
            return Err(
                "slack automation channel_id must reference a channel bound to the workspace",
            );
        }
    }
    if let Some(repo) = &cond.repository {
        if rule.source != AutomationSource::Github {
            return Err("repository condition is only valid on github automation rules");
        }
        if !is_valid_repository_slug(repo) {
            return Err("github repository condition must use owner/repo format");
        }
    }
    if let Some(prefix) = &cond.issue_key_prefix {
        if rule.source != AutomationSource::Jira {
            return Err("issue_key_prefix condition is only valid on jira automation rules");
        }
        if !is_valid_issue_key_prefix(prefix) {
            return Err("jira issue_key_prefix must use alphanumeric characters and hyphens");
        }
    }
    if let Some(site_id) = &cond.site_id {
        if rule.source != AutomationSource::Jira {
            return Err("site_id condition is only valid on jira automation rules");
        }
        if !is_valid_label(site_id) {
            return Err("jira site_id condition must be non-empty without control characters");
        }
    }
    if !cond.labels.is_empty() {
        if !matches!(
            rule.source,
            AutomationSource::Github | AutomationSource::Jira
        ) {
            return Err("labels condition is only valid on github or jira automation rules");
        }
        let mut seen = BTreeSet::new();
        for label in &cond.labels {
            if !is_valid_label(label) || !seen.insert(label.to_ascii_lowercase()) {
                return Err("provide distinct non-empty labels on automation conditions");
            }
        }
    }
    if let Some(issue_type) = &cond.issue_type {
        if !matches!(
            rule.source,
            AutomationSource::Github | AutomationSource::Jira
        ) {
            return Err("issue_type condition is only valid on github or jira automation rules");
        }
        if !is_valid_label(issue_type) {
            return Err("issue_type condition must be non-empty without control characters");
        }
    }
    Ok(())
}

fn is_vacuous_wildcard(pattern: &str) -> bool {
    pattern
        .chars()
        .all(|c| matches!(c, '*' | '?') || c.is_whitespace())
}

fn is_valid_repository_slug(repo: &str) -> bool {
    if !is_valid_label(repo) || repo.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty() && !name.is_empty() && !name.contains('/')
}

fn is_valid_issue_key_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.len() <= 32
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Evaluates whether an enabled [`AutomationRule`] matches `input`.
#[must_use]
pub fn rule_matches(rule: &AutomationRule, input: &RoutingInput<'_>) -> bool {
    if !rule.enabled || rule.source != input.source {
        return false;
    }
    let cond = &rule.conditions;
    if let Some(want_channel) = &cond.channel_id {
        if input.channel_id != Some(want_channel.as_str()) {
            return false;
        }
    }
    if let Some(want_repo) = &cond.repository {
        let Some(got_repo) = input.repository else {
            return false;
        };
        if !got_repo.eq_ignore_ascii_case(want_repo) {
            return false;
        }
    }
    if let Some(want_prefix) = &cond.issue_key_prefix {
        let Some(got_key) = input.issue_key else {
            return false;
        };
        let want_lower = want_prefix.to_ascii_lowercase();
        let got_lower = got_key.to_ascii_lowercase();
        let matches_prefix = if want_lower.ends_with('-') {
            got_lower.starts_with(&want_lower)
        } else {
            got_lower == want_lower || got_lower.starts_with(&format!("{want_lower}-"))
        };
        if !matches_prefix {
            return false;
        }
    }
    if let Some(want_site) = &cond.site_id {
        let Some(got_site) = input.site_id else {
            return false;
        };
        if !got_site.eq_ignore_ascii_case(want_site) {
            return false;
        }
    }
    if let Some(want_type) = &cond.issue_type {
        let Some(got_type) = input.issue_type else {
            return false;
        };
        if !got_type.eq_ignore_ascii_case(want_type) {
            return false;
        }
    }
    if !cond.labels.iter().all(|want| {
        input
            .labels
            .iter()
            .any(|got| got.eq_ignore_ascii_case(want))
    }) {
        return false;
    }
    pattern_matches_input(&rule.pattern, input)
}

fn pattern_matches_input(pattern: &str, input: &RoutingInput<'_>) -> bool {
    let haystacks = [
        Some(input.text),
        input.external_id,
        input.repository,
        input.issue_key,
    ];
    let has_wildcard = pattern.contains('*') || pattern.contains('?');
    for candidate in haystacks.into_iter().flatten() {
        if has_wildcard {
            if glob_match_ci(pattern, candidate) {
                return true;
            }
        } else if contains_phrase_ci(candidate, pattern) {
            return true;
        }
    }
    for label in input.labels {
        if has_wildcard {
            if glob_match_ci(pattern, label) {
                return true;
            }
        } else if contains_phrase_ci(label, pattern) {
            return true;
        }
    }
    false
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

/// Extracts a GitHub `owner/repo` slug from an ingestion envelope's fingerprint or external id.
#[must_use]
pub fn extract_github_repository(envelope: &WorkItemEnvelope) -> Option<String> {
    GitHubTicket::from_fingerprint(&envelope.fingerprint)
        .or_else(|| match envelope.source {
            WorkItemSource::Github => GitHubTicket::from_reference(&envelope.external_id),
            _ => None,
        })
        .map(|ticket| ticket.repository().to_owned())
}

/// Extracts a Jira `site_id` from a canonical `jira:<site_id>:<issue_key>` fingerprint.
#[must_use]
pub fn extract_jira_site_id(envelope: &WorkItemEnvelope) -> Option<String> {
    let rest = envelope.fingerprint.trim().strip_prefix("jira:")?;
    let (site, issue) = rest.split_once(':')?;
    let site = site.trim();
    if site.is_empty() || issue.trim().is_empty() {
        return None;
    }
    Some(site.to_string())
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
            if cand.is_channel_default {
                score = score.saturating_add(SCORE_CHANNEL_DEFAULT);
                reasons.push("bound Slack channel default project".to_string());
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
    use crate::workspaces::Channel;

    fn sample_workspace() -> Workspace {
        Workspace {
            id: "checkout".into(),
            name: "Checkout".into(),
            projects: vec!["shop".into(), "mobile".into()],
            channels: vec![Channel {
                team_id: "T1".into(),
                channel_id: "C1".into(),
                project: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn validates_automation_rules_and_rejects_mismatched_source_conditions() {
        let mut ws = sample_workspace();
        ws.automations = vec![
            AutomationRule {
                id: "gh-shop-bugs".into(),
                source: AutomationSource::Github,
                pattern: "*timeout*".into(),
                project: "shop".into(),
                workflow: "yunta/fix".into(),
                enabled: true,
                conditions: AutomationConditions {
                    repository: Some("acme/shop".into()),
                    labels: vec!["bug".into()],
                    ..Default::default()
                },
            },
            AutomationRule {
                id: "slack-mobile".into(),
                source: AutomationSource::Slack,
                pattern: "ios crash".into(),
                project: "mobile".into(),
                workflow: "review".into(),
                enabled: true,
                conditions: AutomationConditions {
                    channel_id: Some("C1".into()),
                    ..Default::default()
                },
            },
        ];
        assert!(validate_automations(&ws).is_ok());

        // Vacuous wildcard without explicit scoping condition is rejected.
        ws.automations.push(AutomationRule {
            id: "too-broad".into(),
            source: AutomationSource::Slack,
            pattern: "*".into(),
            project: "shop".into(),
            workflow: "review".into(),
            enabled: true,
            conditions: AutomationConditions::default(),
        });
        assert!(validate_automations(&ws).is_err());

        // Cross-source condition (repository on Slack rule) is rejected.
        ws.automations.pop();
        ws.automations.push(AutomationRule {
            id: "bad-cond".into(),
            source: AutomationSource::Slack,
            pattern: "checkout".into(),
            project: "shop".into(),
            workflow: "review".into(),
            enabled: true,
            conditions: AutomationConditions {
                repository: Some("acme/shop".into()),
                ..Default::default()
            },
        });
        assert!(validate_automations(&ws).is_err());
    }

    #[test]
    fn matches_patterns_and_source_conditions_deterministically() {
        let rule = AutomationRule {
            id: "jira-pay".into(),
            source: AutomationSource::Jira,
            pattern: "*settlement*".into(),
            project: "shop".into(),
            workflow: "yunta/fix".into(),
            enabled: true,
            conditions: AutomationConditions {
                issue_key_prefix: Some("PAY-".into()),
                labels: vec!["urgent".into()],
                issue_type: Some("Bug".into()),
                ..Default::default()
            },
        };
        let labels = vec!["Urgent".to_string(), "backend".to_string()];
        let good = RoutingInput {
            source: AutomationSource::Jira,
            text: "Daily settlement job stalls on retry",
            channel_id: None,
            repository: None,
            issue_key: Some("PAY-42"),
            site_id: Some("acme"),
            external_id: Some("PAY-42"),
            labels: &labels,
            issue_type: Some("bug"),
        };
        assert!(rule_matches(&rule, &good));

        let wrong_prefix = RoutingInput {
            issue_key: Some("OPS-42"),
            ..good
        };
        assert!(!rule_matches(&rule, &wrong_prefix));

        let mut disabled = rule.clone();
        disabled.enabled = false;
        assert!(!rule_matches(&disabled, &good));
    }

    /// A rule for a repository holds for its tickets in any case. The external id says the repository
    /// when the fingerprint is not GitHub's own, and only for an envelope that comes from GitHub.
    /// Reached by: `crates/domain/src/ticket.rs`
    #[test]
    fn a_github_ticket_says_its_repository_in_any_case() {
        let repository = |source: &str, external_id: &str, fingerprint: &str| {
            let envelope = serde_json::from_value(serde_json::json!({
                "source": source,
                "external_id": external_id,
                "fingerprint": fingerprint,
                "idempotency_key": "7",
                "target": {"project_id": "shop", "workflow": "yunta/fix"},
                "payload": {"title": "The cart is empty"},
            }));
            extract_github_repository(&envelope.unwrap())
        };
        for (source, external_id, fingerprint) in [
            ("github", "issue-7", "github:Acme/App#7"),
            ("github", "issue-7", " GitHub:acme/app#7 "),
            ("github", "Acme/App#7", "cart-7"),
            ("workspace", "issue-7", "github:acme/app#7"),
        ] {
            assert_eq!(
                repository(source, external_id, fingerprint).as_deref(),
                Some("acme/app"),
                "{fingerprint}"
            );
        }
        for (source, external_id, fingerprint) in [
            ("github", "issue-7", "cart-7"),
            ("jira", "acme/app#7", "jira:acme:PAY-7"),
            ("github", "acme/app/more#7", "cart-7"),
        ] {
            assert_eq!(repository(source, external_id, fingerprint), None);
        }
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
                matched_rule: Some("slack-checkout".into()),
                is_channel_default: false,
            },
            DiagnosisCandidate {
                project: "mobile".into(),
                workflow: "review".into(),
                description: "Review mobile layout changes".into(),
                metadata: "inputs: review".into(),
                matched_rule: None,
                is_channel_default: false,
            },
        ];
        let det = diagnose_deterministic("Fix checkout retry timeout in shop", &candidates);
        assert_eq!(det.len(), 2);
        assert_eq!(det[0].project, "shop");
        assert_eq!(det[0].workflow, "yunta/fix");
        assert_eq!(det[0].matched_rule.as_deref(), Some("slack-checkout"));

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
        assert_eq!(sanitized[0].matched_rule.as_deref(), Some("slack-checkout"));
    }
}
