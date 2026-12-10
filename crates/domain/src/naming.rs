//! Configurable workspace branch and worktree naming templates decoupled from
//! internal run identity.
//!
//! Evaluates pure `${...}` expressions with optional `?` absence semantics and
//! eight deterministic string helpers (`slug`, `lower`, `upper`, `replace`,
//! `trim`, `truncate`, `coalesce`, `present`), runs a 7-step git ref
//! normalization pipeline, enforces collision fallback strategies, and prevents
//! worktree path traversal. Compiles cleanly for `wasm32-unknown-unknown`.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default maximum branch name length after normalization.
pub const DEFAULT_MAX_BRANCH_LEN: usize = 120;

/// Short run identifier length used in default templates and tiebreakers.
const SHORT_ID_LEN: usize = 8;

/// Short project identifier suffix length ensuring collision-free project slugs.
const PROJECT_SLUG_SUFFIX_LEN: usize = 6;

/// Collision strategy for branch or worktree naming.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CollisionStrategy {
    #[default]
    FallbackTemplate,
    Fail,
}

/// Final tiebreaker applied when the fallback template still collides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FinalTiebreaker {
    #[default]
    Ulid,
    Fail,
}

/// Variable definition under `workspace.vars`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceVarSpec {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub map: BTreeMap<String, String>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub expr: Option<String>,
}

/// Branch naming configuration under `workspace.branch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BranchNamingConfig {
    pub template: String,
    #[serde(default)]
    pub strategy: CollisionStrategy,
    #[serde(default)]
    pub fallback_template: Option<String>,
    #[serde(default)]
    pub final_tiebreaker: FinalTiebreaker,
    #[serde(default)]
    pub edit_template: Option<String>,
    #[serde(default)]
    pub protected_patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub sanitize: bool,
    #[serde(default = "default_true")]
    pub collapse_empty_segments: bool,
    #[serde(default = "default_max_branch_len")]
    pub max_length: usize,
}

const fn default_true() -> bool {
    true
}

const fn default_max_branch_len() -> usize {
    DEFAULT_MAX_BRANCH_LEN
}

impl Default for BranchNamingConfig {
    fn default() -> Self {
        Self {
            template: "${run.short_id}".to_string(),
            strategy: CollisionStrategy::FallbackTemplate,
            fallback_template: Some("${run.short_id}-${slug(workflow.name, 24)}".to_string()),
            final_tiebreaker: FinalTiebreaker::Ulid,
            edit_template: Some("edit/${workflow.name}-${edit.short_id}".to_string()),
            protected_patterns: vec!["main".to_string(), "master".to_string()],
            sanitize: true,
            collapse_empty_segments: true,
            max_length: DEFAULT_MAX_BRANCH_LEN,
        }
    }
}

/// Worktree relative path configuration under `workspace.worktree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeNamingConfig {
    pub rel_path: String,
    #[serde(default)]
    pub strategy: CollisionStrategy,
    #[serde(default)]
    pub fallback_rel_path: Option<String>,
}

impl Default for WorktreeNamingConfig {
    fn default() -> Self {
        Self {
            rel_path: "${project.slug}/${run.short_id}".to_string(),
            strategy: CollisionStrategy::FallbackTemplate,
            fallback_rel_path: Some("${project.slug}/${run.short_id}-wt".to_string()),
        }
    }
}

/// Complete workspace naming configuration (`workspace.{vars,branch,worktree}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceNamingConfig {
    #[serde(default)]
    pub vars: BTreeMap<String, WorkspaceVarSpec>,
    #[serde(default)]
    pub branch: BranchNamingConfig,
    #[serde(default)]
    pub worktree: WorktreeNamingConfig,
}

/// Inputs provided when rendering workspace naming templates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NamingContext {
    pub project_slug: String,
    pub workflow_name: String,
    pub run_id: String,
    #[serde(default)]
    pub edit_id: Option<String>,
    #[serde(default)]
    pub work_item_key: Option<String>,
    #[serde(default)]
    pub work_item_title: Option<String>,
    #[serde(default)]
    pub work_item_issue_type: Option<String>,
}

/// Result of resolving workspace branch and worktree relative path templates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedWorkspaceNames {
    pub branch_name: String,
    pub worktree_rel_path: String,
    pub used_fallback: bool,
    pub used_tiebreaker: bool,
    pub resolved_vars: BTreeMap<String, String>,
}

/// Failure resolving a workspace branch or worktree template.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum NamingError {
    #[error("required template variable `{0}` is absent")]
    MissingVariable(String),
    #[error("branch `{0}` is not a valid git branch ref")]
    InvalidBranchRef(String),
    #[error("branch `{0}` matches a protected branch pattern")]
    ProtectedBranch(String),
    #[error("branch `{0}` collides with an existing active branch")]
    BranchCollision(String),
    #[error("worktree relative path `{0}` is unsafe (must be relative without `..`)")]
    UnsafeWorktreePath(String),
    #[error("worktree relative path `{0}` collides with an active worktree")]
    WorktreeCollision(String),
}

/// Builds a collision-free lowercase `project.slug`:
/// `${owner}/${repo}-${short6}` when a forge owner is known, or `${dir}-${short6}` locally.
#[must_use]
pub fn build_project_slug(owner: Option<&str>, repo_or_dir: &str, project_id: &str) -> String {
    let suffix: String = project_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(PROJECT_SLUG_SUFFIX_LEN)
        .collect::<String>()
        .to_ascii_lowercase();
    let suffix = if suffix.is_empty() {
        "local0".to_string()
    } else {
        suffix
    };
    let repo_clean = slugify(repo_or_dir, 40);
    if let Some(own) = owner.filter(|s| !s.trim().is_empty()) {
        format!("{}/{repo_clean}-{suffix}", slugify(own, 32))
    } else {
        format!("{repo_clean}-{suffix}")
    }
}

/// Resolves branch and worktree names through the 7-step normalization pipeline
/// and collision fallback rules.
pub fn resolve_workspace_names(
    cfg: &WorkspaceNamingConfig,
    ctx: &NamingContext,
    active_branches: &BTreeSet<String>,
    active_worktrees: &BTreeSet<String>,
) -> Result<ResolvedWorkspaceNames, NamingError> {
    let mut env = base_env(ctx);

    // Step 1: evaluate `workspace.vars` deterministically in key order.
    let mut resolved_vars = BTreeMap::new();
    for (var_name, spec) in &cfg.vars {
        let val = if let Some(expr) = &spec.expr {
            eval_expr(expr, &env)?
        } else if let Some(from) = &spec.from {
            let raw = lookup_var(from, &env)?;
            raw.as_deref()
                .and_then(|v| spec.map.get(v).cloned())
                .or_else(|| spec.default.clone())
                .unwrap_or_default()
        } else {
            spec.default.clone().unwrap_or_default()
        };
        env.insert(format!("vars.{var_name}"), val.clone());
        resolved_vars.insert(var_name.clone(), val);
    }

    // Steps 2..7 for primary branch template.
    let mut used_fallback = false;
    let mut used_tiebreaker = false;
    let primary = render_and_normalize_branch(&cfg.branch.template, &env, &cfg.branch)?;

    let branch_name = if !branch_collides(&primary, active_branches) {
        primary
    } else {
        match cfg.branch.strategy {
            CollisionStrategy::Fail => return Err(NamingError::BranchCollision(primary)),
            CollisionStrategy::FallbackTemplate => {
                used_fallback = true;
                let fb_tmpl = cfg
                    .branch
                    .fallback_template
                    .as_deref()
                    .unwrap_or("${run.short_id}");
                let fb = render_and_normalize_branch(fb_tmpl, &env, &cfg.branch)?;
                if !branch_collides(&fb, active_branches) {
                    fb
                } else {
                    match cfg.branch.final_tiebreaker {
                        FinalTiebreaker::Fail => return Err(NamingError::BranchCollision(fb)),
                        FinalTiebreaker::Ulid => {
                            used_tiebreaker = true;
                            let tied = format!("{fb}-{}", short_ulid(&ctx.run_id));
                            let normalized = normalize_branch_string(&tied, &cfg.branch)?;
                            if branch_collides(&normalized, active_branches) {
                                return Err(NamingError::BranchCollision(normalized));
                            }
                            normalized
                        }
                    }
                }
            }
        }
    };

    // Worktree relative path resolution & safety check.
    let primary_wt = render_worktree_rel_path(&cfg.worktree.rel_path, &env)?;
    let worktree_rel_path = if !active_worktrees.contains(&primary_wt) {
        primary_wt
    } else {
        match cfg.worktree.strategy {
            CollisionStrategy::Fail => return Err(NamingError::WorktreeCollision(primary_wt)),
            CollisionStrategy::FallbackTemplate => {
                used_fallback = true;
                let fb_tmpl = cfg
                    .worktree
                    .fallback_rel_path
                    .as_deref()
                    .unwrap_or("${project.slug}/${run.short_id}");
                let fb = render_worktree_rel_path(fb_tmpl, &env)?;
                if !active_worktrees.contains(&fb) {
                    fb
                } else {
                    used_tiebreaker = true;
                    let tied = format!("{fb}-{}", short_ulid(&ctx.run_id));
                    validate_worktree_rel_path(&tied)?;
                    tied
                }
            }
        }
    };

    Ok(ResolvedWorkspaceNames {
        branch_name,
        worktree_rel_path,
        used_fallback,
        used_tiebreaker,
        resolved_vars,
    })
}

fn base_env(ctx: &NamingContext) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("project.slug".to_string(), ctx.project_slug.clone());
    env.insert("workflow.name".to_string(), ctx.workflow_name.clone());
    env.insert("run.id".to_string(), ctx.run_id.clone());
    env.insert("run.short_id".to_string(), short_ulid(&ctx.run_id));
    if let Some(ed) = &ctx.edit_id {
        env.insert("edit.short_id".to_string(), short_ulid(ed));
    }
    if let Some(k) = &ctx.work_item_key {
        if !k.trim().is_empty() {
            env.insert("work_item.external_id".to_string(), k.clone());
            env.insert("work_item.key".to_string(), k.clone());
        }
    }
    if let Some(t) = &ctx.work_item_title {
        if !t.trim().is_empty() {
            env.insert("work_item.title".to_string(), t.clone());
        }
    }
    if let Some(ty) = &ctx.work_item_issue_type {
        if !ty.trim().is_empty() {
            env.insert("work_item.issue_type".to_string(), ty.clone());
        }
    }
    env
}

fn short_ulid(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if clean.len() <= SHORT_ID_LEN {
        if clean.is_empty() {
            "run00000".to_string()
        } else {
            clean
        }
    } else {
        clean
            .get(clean.len() - SHORT_ID_LEN..)
            .unwrap_or("run00000")
            .to_string()
    }
}

fn render_and_normalize_branch(
    template: &str,
    env: &BTreeMap<String, String>,
    cfg: &BranchNamingConfig,
) -> Result<String, NamingError> {
    let rendered = render_template(template, env)?;
    normalize_branch_string(&rendered, cfg)
}

fn normalize_branch_string(raw: &str, cfg: &BranchNamingConfig) -> Result<String, NamingError> {
    // Step 3 & 4: sanitize segments and collapse empty segments.
    let mut segments: Vec<String> = Vec::new();
    for seg in raw.split('/') {
        let cleaned = if cfg.sanitize {
            sanitize_branch_segment(seg)
        } else {
            seg.trim().to_string()
        };
        if cleaned.is_empty() {
            if !cfg.collapse_empty_segments {
                return Err(NamingError::InvalidBranchRef(raw.to_string()));
            }
            continue;
        }
        segments.push(cleaned);
    }
    let mut candidate = segments.join("/");

    // Step 5: truncate to max_length cleanly on ASCII/char boundaries.
    let max_len = cfg.max_length.max(8);
    if candidate.len() > max_len {
        let mut end = max_len;
        while end > 0 && !candidate.is_char_boundary(end) {
            end -= 1;
        }
        candidate.truncate(end);
    }

    // Step 6: post-truncation strip of trailing `.`, `.lock`, `/`, `-`.
    loop {
        let before = candidate.len();
        while candidate.ends_with(['.', '/', '-', '_']) {
            candidate.pop();
        }
        if let Some(stripped) = candidate.strip_suffix(".lock") {
            candidate = stripped.to_string();
        }
        if candidate.len() == before {
            break;
        }
    }

    if candidate.is_empty() {
        return Err(NamingError::InvalidBranchRef(raw.to_string()));
    }

    // Step 7: validate git ref-format & protected patterns.
    if !is_valid_git_branch_ref(&candidate) {
        return Err(NamingError::InvalidBranchRef(candidate));
    }
    for pattern in &cfg.protected_patterns {
        if matches_branch_pattern(pattern, &candidate) {
            return Err(NamingError::ProtectedBranch(candidate));
        }
    }
    Ok(candidate)
}

fn sanitize_branch_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    let mut last_dash = false;
    for ch in seg.chars() {
        let valid = ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.');
        if valid {
            if ch == '-' {
                if !last_dash && !out.is_empty() {
                    out.push('-');
                    last_dash = true;
                }
            } else {
                out.push(ch);
                last_dash = false;
            }
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let out = out.replace("..", "-");
    let mut trimmed = out
        .trim_matches(|c| matches!(c, '.' | '-' | '_'))
        .to_string();
    while let Some(s) = trimmed.strip_suffix(".lock") {
        trimmed = s.trim_matches(|c| matches!(c, '.' | '-' | '_')).to_string();
    }
    trimmed
}

/// Checks git's `git check-ref-format --branch` structural rules in pure Rust.
#[must_use]
pub fn is_valid_git_branch_ref(name: &str) -> bool {
    if name.is_empty()
        || name == "@"
        || name.starts_with('/')
        || name.ends_with('/')
        || name.starts_with('-')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name.contains('\\')
    {
        return false;
    }
    for seg in name.split('/') {
        if seg.is_empty() || seg.starts_with('.') || seg.ends_with('.') || seg.ends_with(".lock") {
            return false;
        }
    }
    name.bytes()
        .all(|b| b > 0x20 && b != 0x7f && !matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'['))
}

fn branch_collides(candidate: &str, active: &BTreeSet<String>) -> bool {
    if active.contains(candidate) {
        return true;
    }
    // Check git ref hierarchy conflict (`foo` vs `foo/bar`).
    let candidate_prefix = format!("{candidate}/");
    for existing in active {
        if existing.starts_with(&candidate_prefix) {
            return true;
        }
        let existing_prefix = format!("{existing}/");
        if candidate.starts_with(&existing_prefix) {
            return true;
        }
    }
    false
}

fn matches_branch_pattern(pattern: &str, branch: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("/*") {
        branch == prefix || branch.starts_with(&format!("{prefix}/"))
    } else {
        pattern == branch
    }
}

fn render_worktree_rel_path(
    template: &str,
    env: &BTreeMap<String, String>,
) -> Result<String, NamingError> {
    let rendered = render_template(template, env)?;
    let segments: Vec<String> = rendered
        .split('/')
        .map(sanitize_branch_segment)
        .filter(|s| !s.is_empty())
        .collect();
    let rel = segments.join("/");
    validate_worktree_rel_path(&rel)?;
    Ok(rel)
}

/// Validates that a worktree relative path stays strictly relative with no `..` traversal.
pub fn validate_worktree_rel_path(rel: &str) -> Result<(), NamingError> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains(':') {
        return Err(NamingError::UnsafeWorktreePath(rel.to_string()));
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(NamingError::UnsafeWorktreePath(rel.to_string()));
        }
    }
    Ok(())
}

/// Renders a `${...}` template string against `env`.
pub fn render_template(
    template: &str,
    env: &BTreeMap<String, String>,
) -> Result<String, NamingError> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("${") {
        out.push_str(rest.get(..open).unwrap_or(""));
        let after = rest.get(open + 2..).unwrap_or("");
        let Some(close) = find_matching_brace(after) else {
            out.push_str("${");
            out.push_str(after);
            return Ok(out);
        };
        let expr = after.get(..close).unwrap_or("").trim();
        let val = eval_expr(expr, env)?;
        out.push_str(&val);
        rest = after.get(close + 1..).unwrap_or("");
    }
    out.push_str(rest);
    Ok(out)
}

fn find_matching_brace(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_quotes = false;
    for (idx, ch) in s.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '{' if !in_quotes => depth += 1,
            '}' if !in_quotes => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn eval_expr(expr: &str, env: &BTreeMap<String, String>) -> Result<String, NamingError> {
    let expr = expr.trim();
    if expr.starts_with('"') && expr.ends_with('"') && expr.len() >= 2 {
        return Ok(expr.get(1..expr.len() - 1).unwrap_or("").to_string());
    }
    if let Some(open) = expr.find('(') {
        if expr.ends_with(')') {
            let func = expr.get(..open).unwrap_or("").trim();
            let inner = expr.get(open + 1..expr.len() - 1).unwrap_or("");
            let args = split_args(inner);
            return eval_helper(func, &args, env);
        }
    }
    Ok(lookup_var(expr, env)?.unwrap_or_default())
}

fn eval_helper(
    func: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<String, NamingError> {
    match func {
        "slug" => {
            let input = args
                .first()
                .map(|a| eval_expr(a, env))
                .transpose()?
                .unwrap_or_default();
            let max_len = args
                .get(1)
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(40);
            Ok(slugify(&input, max_len))
        }
        "lower" => Ok(args
            .first()
            .map(|a| eval_expr(a, env))
            .transpose()?
            .unwrap_or_default()
            .to_ascii_lowercase()),
        "upper" => Ok(args
            .first()
            .map(|a| eval_expr(a, env))
            .transpose()?
            .unwrap_or_default()
            .to_ascii_uppercase()),
        "trim" => Ok(args
            .first()
            .map(|a| eval_expr(a, env))
            .transpose()?
            .unwrap_or_default()
            .trim()
            .to_string()),
        "truncate" => {
            let input = args
                .first()
                .map(|a| eval_expr(a, env))
                .transpose()?
                .unwrap_or_default();
            let max_len = args
                .get(1)
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(40);
            Ok(input.chars().take(max_len).collect())
        }
        "replace" => {
            let input = args
                .first()
                .map(|a| eval_expr(a, env))
                .transpose()?
                .unwrap_or_default();
            let from = args
                .get(1)
                .map(|a| eval_expr(a, env))
                .transpose()?
                .unwrap_or_default();
            let to = args
                .get(2)
                .map(|a| eval_expr(a, env))
                .transpose()?
                .unwrap_or_default();
            Ok(input.replace(&from, &to))
        }
        "coalesce" => {
            for arg in args {
                let v = eval_expr(arg, env)?;
                if !v.trim().is_empty() {
                    return Ok(v);
                }
            }
            Ok(String::new())
        }
        "present" => {
            let v = args
                .first()
                .map(|a| eval_expr(a, env))
                .transpose()?
                .unwrap_or_default();
            Ok(if v.trim().is_empty() { "false" } else { "true" }.to_string())
        }
        _ => Ok(String::new()),
    }
}

fn lookup_var(raw: &str, env: &BTreeMap<String, String>) -> Result<Option<String>, NamingError> {
    let (key, optional) = match raw.strip_suffix('?') {
        Some(k) => (k.trim(), true),
        None => (raw.trim(), false),
    };
    if let Some(val) = env.get(key) {
        if !val.trim().is_empty() {
            return Ok(Some(val.clone()));
        }
    }
    if optional {
        Ok(None)
    } else {
        Err(NamingError::MissingVariable(key.to_string()))
    }
}

fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut curr = String::new();
    let mut depth = 0usize;
    let mut in_quotes = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                curr.push(ch);
            }
            '(' if !in_quotes => {
                depth += 1;
                curr.push(ch);
            }
            ')' if !in_quotes => {
                depth = depth.saturating_sub(1);
                curr.push(ch);
            }
            ',' if !in_quotes && depth == 0 => {
                out.push(curr.trim().to_string());
                curr.clear();
            }
            _ => curr.push(ch),
        }
    }
    if !curr.trim().is_empty() {
        out.push(curr.trim().to_string());
    }
    out
}

/// Converts arbitrary text into a lowercase ASCII hyphen-delimited slug capped at `max_len`.
#[must_use]
pub fn slugify(input: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn resolves_gitflow_template_with_vars_and_collision_fallbacks() {
        let mut vars = BTreeMap::new();
        let mut map = BTreeMap::new();
        map.insert("Bug".into(), "bugfix".into());
        map.insert("Story".into(), "feature".into());
        vars.insert(
            "flow_prefix".into(),
            WorkspaceVarSpec {
                from: Some("work_item.issue_type?".into()),
                map,
                default: Some("feature".into()),
                expr: None,
            },
        );
        vars.insert(
            "issue_code".into(),
            WorkspaceVarSpec {
                from: None,
                map: BTreeMap::new(),
                default: None,
                expr: Some("coalesce(work_item.external_id?, run.short_id)".into()),
            },
        );
        let cfg = WorkspaceNamingConfig {
            vars,
            branch: BranchNamingConfig {
                template: "${vars.flow_prefix}/${vars.issue_code}-${slug(coalesce(work_item.title?, workflow.name), 32)}".into(),
                fallback_template: Some("${vars.flow_prefix}/${run.short_id}-${vars.issue_code}".into()),
                ..BranchNamingConfig::default()
            },
            ..WorkspaceNamingConfig::default()
        };
        let ctx = NamingContext {
            project_slug: build_project_slug(Some("acme"), "Payments API", "01ARZ3NDEK"),
            workflow_name: "fragua".into(),
            run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            edit_id: None,
            work_item_key: Some("PROJ-5362".into()),
            work_item_title: Some("Fix ../weird.lock payment retry!".into()),
            work_item_issue_type: Some("Bug".into()),
        };

        let first =
            resolve_workspace_names(&cfg, &ctx, &BTreeSet::new(), &BTreeSet::new()).unwrap();
        assert_eq!(
            first.branch_name,
            "bugfix/PROJ-5362-fix-weird-lock-payment-retry"
        );
        assert!(is_valid_git_branch_ref(&first.branch_name));
        assert!(!first.used_fallback);

        // Colliding with active branch invokes fallback_template, and colliding again invokes ULID tiebreaker!
        let mut active = BTreeSet::new();
        active.insert(first.branch_name.clone());
        let second = resolve_workspace_names(&cfg, &ctx, &active, &BTreeSet::new()).unwrap();
        assert!(second.used_fallback);
        assert!(!second.used_tiebreaker);
        assert!(is_valid_git_branch_ref(&second.branch_name));

        active.insert(second.branch_name.clone());
        let third = resolve_workspace_names(&cfg, &ctx, &active, &BTreeSet::new()).unwrap();
        assert!(third.used_fallback);
        assert!(third.used_tiebreaker);
        assert!(is_valid_git_branch_ref(&third.branch_name));
    }

    proptest! {
        #[test]
        fn hostile_titles_always_produce_valid_branch_and_safe_worktree(title in ".{0,240}") {
            let cfg = WorkspaceNamingConfig {
                branch: BranchNamingConfig {
                    template: "feature/${run.short_id}-${slug(coalesce(work_item.title?, workflow.name), 40)}".into(),
                    ..BranchNamingConfig::default()
                },
                ..WorkspaceNamingConfig::default()
            };
            let ctx = NamingContext {
                project_slug: "acme/repo-01arz3".into(),
                workflow_name: "fragua".into(),
                run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
                work_item_title: Some(title),
                ..NamingContext::default()
            };
            let res = resolve_workspace_names(&cfg, &ctx, &BTreeSet::new(), &BTreeSet::new()).unwrap();
            prop_assert!(is_valid_git_branch_ref(&res.branch_name));
            prop_assert!(validate_worktree_rel_path(&res.worktree_rel_path).is_ok());
            prop_assert!(res.branch_name.len() <= cfg.branch.max_length);
        }
    }
}
