//! Pure domain model for federated knowledge sources (`local`, `git`, `rag`),
//! org-catalog anti-hijack validation, frontmatter and `_index.yaml` parsing,
//! RBAC-before-`applies_when` filtering, and deterministic immutable-first
//! byte-budget compilation (`wasm32`-ready).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::{serde_as, OneOrMany};
use thiserror::Error;

/// Minimum precedence reserved exclusively for organization-required sources.
pub const ORG_REQUIRED_PRECEDENCE_FLOOR: u16 = 900;

/// Default total injection byte budget across all compiled knowledge documents (24 KiB).
pub const DEFAULT_KNOWLEDGE_INJECT_BUDGET: usize = 24 * 1024;

/// Maximum compact `on_demand` index summary emitted when optional docs overflow budget (2 KiB).
const MAX_ON_DEMAND_INDEX_BYTES: usize = 2 * 1024;

/// Kind of federated knowledge source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeSourceKind {
    Local,
    Git,
    Rag,
}

/// How documents from a knowledge source enter a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeMode {
    Inject,
    OnDemand,
    #[default]
    Both,
}

/// Document-level visibility narrowing (can only narrow, never widen, source RBAC).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeVisibility {
    #[default]
    AllAuthorized,
    AllowedProjects,
}

/// Declarative configuration for one mounted knowledge source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSourceSpec {
    pub source_id: String,
    pub kind: KnowledgeSourceKind,
    pub location: String,
    #[serde(default)]
    pub git_ref: Option<String>,
    /// Precedence `0..899` for project/person sources; `900..=1000` reserved for org required sources.
    #[serde(default)]
    pub precedence: u16,
    #[serde(default)]
    pub mode: KnowledgeMode,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub allowed_projects: Vec<String>,
    #[serde(default)]
    pub allowed_groups: Vec<String>,
    #[serde(default)]
    pub pinned_sha: Option<String>,
}

/// Failure validating or compiling federated knowledge sources.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum KnowledgeError {
    #[error("project layer cannot override organization catalog source `{0}`")]
    CatalogHijack(String),
    #[error("project/person source `{source_id}` cannot use org-reserved precedence {precedence} (>= {ORG_REQUIRED_PRECEDENCE_FLOOR})")]
    ReservedPrecedence { source_id: String, precedence: u16 },
    #[error("required organization knowledge exceeded injection budget ({used_bytes} > {budget_bytes} bytes)")]
    RequiredBudgetOverflow {
        used_bytes: usize,
        budget_bytes: usize,
    },
}

/// Merges organization catalog sources with project sources while enforcing
/// anti-hijack and precedence-band invariants.
pub fn merge_knowledge_sources(
    org_catalog: &BTreeMap<String, KnowledgeSourceSpec>,
    project_sources: &BTreeMap<String, KnowledgeSourceSpec>,
) -> Result<BTreeMap<String, KnowledgeSourceSpec>, KnowledgeError> {
    let mut merged = org_catalog.clone();
    for (id, spec) in project_sources {
        if org_catalog.contains_key(id) {
            return Err(KnowledgeError::CatalogHijack(id.clone()));
        }
        if spec.precedence >= ORG_REQUIRED_PRECEDENCE_FLOOR || spec.required {
            return Err(KnowledgeError::ReservedPrecedence {
                source_id: id.clone(),
                precedence: spec.precedence,
            });
        }
        merged.insert(id.clone(), spec.clone());
    }
    Ok(merged)
}

/// Inheritable folder/document metadata from `_index.yaml` or YAML frontmatter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeMetadata {
    #[serde(default)]
    pub mode: Option<KnowledgeMode>,
    #[serde(default)]
    pub visibility: KnowledgeVisibility,
    #[serde(default)]
    pub allowed_projects: Vec<String>,
    #[serde(default)]
    pub area: Option<String>,
    #[serde(default)]
    pub applies_when: BTreeMap<String, Vec<String>>,
}

/// One indexed Markdown/text document inside a mounted knowledge source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeDocument {
    pub source_id: String,
    pub path: String,
    pub precedence: u16,
    pub required: bool,
    pub mode: KnowledgeMode,
    pub visibility: KnowledgeVisibility,
    pub source_allowed_projects: Vec<String>,
    pub source_allowed_groups: Vec<String>,
    pub doc_allowed_projects: Vec<String>,
    pub applies_when: BTreeMap<String, Vec<String>>,
    pub sha256: String,
    pub content: String,
}

/// Deterministically compiled knowledge output ready for `runs/<run>/ro/knowledge.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompiledKnowledge {
    pub markdown: String,
    pub injected_bytes: usize,
    pub injected_docs: Vec<String>,
    pub on_demand_docs: Vec<String>,
    pub skipped_unauthorized: usize,
}

/// Checks authoritative source + document RBAC strictly BEFORE `applies_when` relevance scoring.
#[must_use]
pub fn is_document_authorized(
    doc: &KnowledgeDocument,
    project_id: &str,
    actor_groups: &[String],
) -> bool {
    if !doc.source_allowed_projects.is_empty()
        && !doc
            .source_allowed_projects
            .iter()
            .any(|p| project_matches(p, project_id))
    {
        return false;
    }
    if !doc.source_allowed_groups.is_empty()
        && !doc
            .source_allowed_groups
            .iter()
            .any(|g| actor_groups.iter().any(|ag| ag == g))
    {
        return false;
    }
    if doc.visibility == KnowledgeVisibility::AllowedProjects
        && !doc
            .doc_allowed_projects
            .iter()
            .any(|p| project_matches(p, project_id))
    {
        return false;
    }
    true
}

/// Evaluates `applies_when` relevance predicates against free typed project/node `attributes`.
#[must_use]
pub fn matches_applies_when(
    doc: &KnowledgeDocument,
    attributes: &BTreeMap<String, Vec<String>>,
) -> bool {
    for (key, wanted) in &doc.applies_when {
        let Some(actual) = attributes.get(key) else {
            return false;
        };
        if !wanted.iter().any(|w| actual.iter().any(|a| a == w)) {
            return false;
        }
    }
    true
}

/// Compiles authorized, relevant knowledge documents in deterministic
/// `(precedence DESC, source_id ASC, path ASC)` order under `total_budget_bytes`.
///
/// Required org sources enter first and fail explicitly on overflow; optional
/// documents exceeding remaining budget degrade cleanly to `on_demand`.
pub fn compile_knowledge(
    docs: &[KnowledgeDocument],
    project_id: &str,
    actor_groups: &[String],
    attributes: &BTreeMap<String, Vec<String>>,
    total_budget_bytes: usize,
) -> Result<CompiledKnowledge, KnowledgeError> {
    let mut skipped_unauthorized = 0usize;
    let mut authorized: Vec<&KnowledgeDocument> = Vec::new();
    for doc in docs {
        if !is_document_authorized(doc, project_id, actor_groups) {
            skipped_unauthorized += 1;
            continue;
        }
        if matches_applies_when(doc, attributes) {
            authorized.push(doc);
        }
    }

    // Deterministic tie-breaking: precedence DESC, source_id ASC, path ASC.
    authorized.sort_by(|a, b| {
        b.precedence
            .cmp(&a.precedence)
            .then_with(|| a.source_id.cmp(&b.source_id))
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut markdown = String::new();
    let mut injected_bytes = 0usize;
    let mut injected_docs = Vec::new();
    let mut on_demand_docs = Vec::new();

    for doc in authorized {
        let key = format!("{}:{}", doc.source_id, doc.path);
        if doc.mode == KnowledgeMode::OnDemand {
            on_demand_docs.push(key);
            continue;
        }
        let section = format!(
            "## [{}:{}] (precedence {})\n\n{}\n\n",
            doc.source_id,
            doc.path,
            doc.precedence,
            doc.content.trim()
        );
        let next_bytes = injected_bytes.saturating_add(section.len());
        if next_bytes > total_budget_bytes {
            if doc.required || doc.precedence >= ORG_REQUIRED_PRECEDENCE_FLOOR {
                return Err(KnowledgeError::RequiredBudgetOverflow {
                    used_bytes: next_bytes,
                    budget_bytes: total_budget_bytes,
                });
            }
            on_demand_docs.push(key);
        } else {
            markdown.push_str(&section);
            injected_bytes = next_bytes;
            injected_docs.push(key);
        }
    }

    if !on_demand_docs.is_empty() {
        let mut index = String::from("## On-demand knowledge index\n\n");
        for item in &on_demand_docs {
            let line = format!("- `{item}`\n");
            if index.len().saturating_add(line.len()) > MAX_ON_DEMAND_INDEX_BYTES {
                break;
            }
            index.push_str(&line);
        }
        markdown.push_str(&index);
    }

    Ok(CompiledKnowledge {
        markdown,
        injected_bytes,
        injected_docs,
        on_demand_docs,
        skipped_unauthorized,
    })
}

/// Parses optional YAML frontmatter (`---\n...\n---\n` or CRLF) from a Markdown document
/// using `serde-saphyr`, returning `(metadata, body)`. Malformed or unclosed frontmatter fails
/// closed (`AllowedProjects` with empty `allowed_projects`) rather than widening visibility.
#[must_use]
pub fn parse_frontmatter(raw: &str) -> (KnowledgeMetadata, String) {
    match parse_frontmatter_checked(raw) {
        Ok(res) => res,
        Err((meta, body)) => (meta, body),
    }
}

/// Parses optional YAML frontmatter and distinguishes valid documents (`Ok`) from malformed or
/// unclosed frontmatter (`Err((fail_closed_metadata, body))`).
pub fn parse_frontmatter_checked(
    raw: &str,
) -> Result<(KnowledgeMetadata, String), (KnowledgeMetadata, String)> {
    let Some(first_nl) = raw.find('\n') else {
        return Ok((KnowledgeMetadata::default(), raw.to_string()));
    };
    let first_line = raw.get(..first_nl).unwrap_or("");
    let first_trimmed = first_line
        .strip_suffix('\r')
        .unwrap_or(first_line)
        .trim_end_matches([' ', '\t']);
    if first_trimmed != "---" {
        return Ok((KnowledgeMetadata::default(), raw.to_string()));
    }

    let header_start = first_nl + 1;
    let mut cursor = header_start;
    while cursor <= raw.len() {
        let rest = raw.get(cursor..).unwrap_or("");
        let (line_len, has_nl) = match rest.find('\n') {
            Some(pos) => (pos, true),
            None => (rest.len(), false),
        };
        let line = rest.get(..line_len).unwrap_or("");
        let line_trimmed = line
            .strip_suffix('\r')
            .unwrap_or(line)
            .trim_end_matches([' ', '\t']);
        if line_trimmed == "---" {
            let header = raw.get(header_start..cursor).unwrap_or("");
            let body_start = if has_nl {
                cursor + line_len + 1
            } else {
                raw.len()
            };
            let body = raw.get(body_start..).unwrap_or("").to_string();
            return match parse_yaml_meta_checked(header) {
                Some(meta) => Ok((meta, body)),
                None => Err((fail_closed_metadata(), body)),
            };
        }
        if !has_nl {
            break;
        }
        cursor += line_len + 1;
    }

    // Opening `---` without a closing delimiter fails closed rather than widening to AllAuthorized.
    Err((fail_closed_metadata(), String::new()))
}

/// Parses a pure `_index.yaml` metadata file (no `---` delimiters) using `serde-saphyr`.
/// Malformed YAML fails closed (`AllowedProjects` with empty `allowed_projects`).
#[must_use]
pub fn parse_index_yaml(raw: &str) -> KnowledgeMetadata {
    parse_yaml_meta(raw)
}

/// Checked variant of [`parse_index_yaml`] returning `None` when YAML parsing fails.
#[must_use]
pub fn parse_index_yaml_checked(raw: &str) -> Option<KnowledgeMetadata> {
    parse_yaml_meta_checked(raw)
}

#[serde_as]
#[derive(Debug, Default, Deserialize)]
struct RawKnowledgeMetadata {
    #[serde(default)]
    mode: Option<KnowledgeMode>,
    #[serde(default)]
    visibility: Option<KnowledgeVisibility>,
    #[serde(default)]
    #[serde_as(as = "OneOrMany<_>")]
    allowed_projects: Vec<String>,
    #[serde(default)]
    #[serde_as(as = "BTreeMap<_, OneOrMany<_>>")]
    applies_when: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    area: Option<String>,
}

fn fail_closed_metadata() -> KnowledgeMetadata {
    KnowledgeMetadata {
        mode: None,
        visibility: KnowledgeVisibility::AllowedProjects,
        allowed_projects: Vec::new(),
        applies_when: BTreeMap::new(),
        area: None,
    }
}

fn parse_yaml_meta(raw: &str) -> KnowledgeMetadata {
    parse_yaml_meta_checked(raw).unwrap_or_else(fail_closed_metadata)
}

fn parse_yaml_meta_checked(raw: &str) -> Option<KnowledgeMetadata> {
    let has_content = raw.lines().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#')
    });
    if !has_content {
        return Some(KnowledgeMetadata::default());
    }
    let parsed = serde_saphyr::from_str::<RawKnowledgeMetadata>(raw).ok()?;
    let area = parsed.area.filter(|s| !s.trim().is_empty());
    let allowed_projects: Vec<String> = parsed
        .allowed_projects
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let visibility = match parsed.visibility {
        Some(v) => v,
        None if !allowed_projects.is_empty() => KnowledgeVisibility::AllowedProjects,
        None => KnowledgeVisibility::default(),
    };
    let applies_when = parsed
        .applies_when
        .into_iter()
        .map(|(k, vals)| {
            let cleaned: Vec<String> = vals
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            (k, cleaned)
        })
        .collect();
    Some(KnowledgeMetadata {
        mode: parsed.mode,
        visibility,
        allowed_projects,
        applies_when,
        area,
    })
}

/// Returns `true` if `project_id` matches a knowledge `allowed_projects` pattern
/// (`"*"`, `"org/*"`, or exact match).
#[must_use]
pub fn project_matches(pattern: &str, project_id: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("/*") {
        project_id == prefix || project_id.starts_with(&format!("{prefix}/"))
    } else {
        pattern == project_id || pattern == "*"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anti_hijack_refuses_project_override_of_org_catalog_or_reserved_precedence() {
        let mut org = BTreeMap::new();
        org.insert(
            "org-security".into(),
            KnowledgeSourceSpec {
                source_id: "org-security".into(),
                kind: KnowledgeSourceKind::Git,
                location: "https://git.example.invalid/sec.git".into(),
                git_ref: Some("main".into()),
                precedence: 950,
                mode: KnowledgeMode::Inject,
                required: true,
                allowed_projects: vec!["acme/*".into()],
                allowed_groups: Vec::new(),
                pinned_sha: None,
            },
        );

        let mut hijack = BTreeMap::new();
        hijack.insert(
            "org-security".into(),
            KnowledgeSourceSpec {
                source_id: "org-security".into(),
                kind: KnowledgeSourceKind::Git,
                location: "https://evil.invalid/sec.git".into(),
                git_ref: Some("main".into()),
                precedence: 10,
                mode: KnowledgeMode::Both,
                required: false,
                allowed_projects: Vec::new(),
                allowed_groups: Vec::new(),
                pinned_sha: None,
            },
        );
        assert_eq!(
            merge_knowledge_sources(&org, &hijack),
            Err(KnowledgeError::CatalogHijack("org-security".into()))
        );

        let mut bad_prec = BTreeMap::new();
        bad_prec.insert(
            "team-notes".into(),
            KnowledgeSourceSpec {
                source_id: "team-notes".into(),
                kind: KnowledgeSourceKind::Git,
                location: "https://git.example.invalid/team.git".into(),
                git_ref: None,
                precedence: 900,
                mode: KnowledgeMode::Inject,
                required: false,
                allowed_projects: Vec::new(),
                allowed_groups: Vec::new(),
                pinned_sha: None,
            },
        );
        assert_eq!(
            merge_knowledge_sources(&org, &bad_prec),
            Err(KnowledgeError::ReservedPrecedence {
                source_id: "team-notes".into(),
                precedence: 900,
            })
        );
    }

    #[test]
    fn rbac_filters_before_applies_when_and_budget_degrades_optional_docs() {
        let docs = vec![
            KnowledgeDocument {
                source_id: "org-sec".into(),
                path: "secret-payments.md".into(),
                precedence: 950,
                required: true,
                mode: KnowledgeMode::Inject,
                visibility: KnowledgeVisibility::AllAuthorized,
                source_allowed_projects: vec!["acme/payments".into()],
                source_allowed_groups: vec!["security".into()],
                doc_allowed_projects: Vec::new(),
                applies_when: BTreeMap::from([("domain".into(), vec!["payments".into()])]),
                sha256: "aaa".into(),
                content: "Restricted payments rules.".into(),
            },
            KnowledgeDocument {
                source_id: "team".into(),
                path: "a-guide.md".into(),
                precedence: 50,
                required: false,
                mode: KnowledgeMode::Both,
                visibility: KnowledgeVisibility::AllAuthorized,
                source_allowed_projects: Vec::new(),
                source_allowed_groups: Vec::new(),
                doc_allowed_projects: Vec::new(),
                applies_when: BTreeMap::from([("domain".into(), vec!["payments".into()])]),
                sha256: "bbb".into(),
                content: "Short team guide.".into(),
            },
            KnowledgeDocument {
                source_id: "team".into(),
                path: "z-large.md".into(),
                precedence: 10,
                required: false,
                mode: KnowledgeMode::Both,
                visibility: KnowledgeVisibility::AllAuthorized,
                source_allowed_projects: Vec::new(),
                source_allowed_groups: Vec::new(),
                doc_allowed_projects: Vec::new(),
                applies_when: BTreeMap::new(),
                sha256: "ccc".into(),
                content: "x".repeat(500),
            },
        ];

        // Unauthorized project forging `domain: payments` MUST NOT receive `org-sec`.
        let forged_attrs = BTreeMap::from([("domain".into(), vec!["payments".into()])]);
        let compiled = compile_knowledge(&docs, "acme/marketing", &[], &forged_attrs, 200).unwrap();
        assert_eq!(compiled.skipped_unauthorized, 1);
        assert_eq!(compiled.injected_docs, vec!["team:a-guide.md"]);
        assert_eq!(compiled.on_demand_docs, vec!["team:z-large.md"]);
        assert!(!compiled.markdown.contains("Restricted payments rules."));
    }

    #[test]
    fn frontmatter_handles_mixed_eol_empty_trailing_spaces_and_fails_closed_on_unclosed() {
        // LF frontmatter followed by CRLF divider in body must stop at first closing `---`.
        let mixed = "---\nvisibility: allowed_projects\nallowed_projects: [acme/pay]\n---\nLine 1\r\n---\r\nLine 2\n";
        let (meta, body) = parse_frontmatter(mixed);
        assert_eq!(meta.visibility, KnowledgeVisibility::AllowedProjects);
        assert_eq!(meta.allowed_projects, vec!["acme/pay"]);
        assert_eq!(body, "Line 1\r\n---\r\nLine 2\n");

        // Empty frontmatter with trailing spaces on closing delimiter.
        let empty = "---\n---   \nBody text\n";
        let (meta_empty, body_empty) = parse_frontmatter(empty);
        assert_eq!(meta_empty.visibility, KnowledgeVisibility::AllAuthorized);
        assert_eq!(body_empty, "Body text\n");

        // Unclosed frontmatter fails closed (never AllAuthorized).
        let unclosed = "---\nvisibility: allowed_projects\nallowed_projects: [acme/pay]\nno close";
        let (meta_unclosed, body_unclosed) = parse_frontmatter(unclosed);
        assert_eq!(
            meta_unclosed.visibility,
            KnowledgeVisibility::AllowedProjects
        );
        assert!(meta_unclosed.allowed_projects.is_empty());
        assert!(body_unclosed.is_empty());
    }
}
