//! Pure domain model for federated knowledge sources (`local`, `git`, `rag`),
//! org-catalog anti-hijack validation, frontmatter and `_index.yaml` parsing,
//! RBAC-before-`applies_when` filtering, and deterministic immutable-first
//! byte-budget compilation (`wasm32`-ready).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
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

/// Parses optional YAML frontmatter (`---\n...\n---\n`) from a Markdown document,
/// returning `(metadata, body)`.
#[must_use]
pub fn parse_frontmatter(raw: &str) -> (KnowledgeMetadata, String) {
    let Some(rest) = raw.strip_prefix("---\n") else {
        return (KnowledgeMetadata::default(), raw.to_string());
    };
    let Some(end) = rest.find("\n---\n") else {
        return (KnowledgeMetadata::default(), raw.to_string());
    };
    let header = rest.get(..end).unwrap_or("");
    let body = rest.get(end + 5..).unwrap_or("");
    let meta = parse_simple_meta(header);
    (meta, body.to_string())
}

/// Parses a pure `_index.yaml` metadata file (no `---` delimiters).
#[must_use]
pub fn parse_index_yaml(raw: &str) -> KnowledgeMetadata {
    parse_simple_meta(raw)
}

fn parse_simple_meta(raw: &str) -> KnowledgeMetadata {
    let mut meta = KnowledgeMetadata::default();
    let mut in_applies = false;
    let mut in_allowed_projects = false;
    let mut current_applies_key: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if indent == 0 {
            in_applies = trimmed == "applies_when:";
            in_allowed_projects = trimmed == "allowed_projects:";
            current_applies_key = None;
            if in_applies || in_allowed_projects {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let val = v.trim().trim_matches('"');
                match k.trim() {
                    "mode" => {
                        meta.mode = match val {
                            "inject" => Some(KnowledgeMode::Inject),
                            "on_demand" => Some(KnowledgeMode::OnDemand),
                            "both" => Some(KnowledgeMode::Both),
                            _ => None,
                        };
                    }
                    "visibility" if val == "allowed_projects" => {
                        meta.visibility = KnowledgeVisibility::AllowedProjects;
                    }
                    "allowed_projects" => {
                        meta.allowed_projects = parse_list_val(val);
                    }
                    "area" if !val.is_empty() => {
                        meta.area = Some(val.to_string());
                    }
                    _ => {}
                }
            }
        } else if in_allowed_projects {
            if let Some(item) = trimmed.strip_prefix('-') {
                let val = item.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    meta.allowed_projects.push(val.to_string());
                }
            }
        } else if in_applies {
            if let Some(item) = trimmed.strip_prefix('-') {
                if let Some(ref key) = current_applies_key {
                    let val = item.trim().trim_matches('"').trim_matches('\'');
                    if !val.is_empty() {
                        meta.applies_when
                            .entry(key.clone())
                            .or_default()
                            .push(val.to_string());
                    }
                }
            } else if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_string();
                let vals = parse_list_val(v.trim());
                current_applies_key = Some(key.clone());
                meta.applies_when.insert(key, vals);
            }
        }
    }
    meta
}

fn parse_list_val(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        inner
            .split(',')
            .map(|item| item.trim().trim_matches('"').trim_matches('\'').to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        let single = trimmed.trim_matches('"').trim_matches('\'');
        if single.is_empty() {
            Vec::new()
        } else {
            vec![single.to_string()]
        }
    }
}

fn project_matches(pattern: &str, project_id: &str) -> bool {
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
}
