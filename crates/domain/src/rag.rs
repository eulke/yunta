//! Federated `kind: rag` knowledge configuration, anti-SSRF endpoint validation,
//! deterministic replay keying `(run_id, node_path, visit_index, source_id, query_digest)`,
//! and bounded chunk filtering/deduplication (`wasm32`-ready).

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Hard ceiling on `top_k` results requested from a RAG endpoint.
pub const MAX_RAG_TOP_K: usize = 20;

/// Default maximum bytes per returned RAG chunk (`1.5 KiB`).
pub const DEFAULT_RAG_MAX_CHUNK_BYTES: usize = 1_536;

/// Default maximum aggregate bytes across one RAG response (`12 KiB`).
pub const DEFAULT_RAG_MAX_RESPONSE_BYTES: usize = 12 * 1024;

/// Default minimum similarity score in milli-units (`450` = `0.45`).
pub const DEFAULT_RAG_MIN_SCORE_MILLI: u32 = 450;

/// Default `top_k` chunks per RAG query.
pub const DEFAULT_RAG_TOP_K: usize = 6;

/// Vendor-neutral transport used by Control-Plane RAG sources.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RagTransport {
    #[default]
    Http,
    McpStreamableHttp,
}

/// Trust level of chunks returned by a RAG endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RagTrustLevel {
    Curated,
    #[default]
    ExternalUntrusted,
}

/// Authentication strategy binding credentials strictly per `source_id`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RagAuthMode {
    #[default]
    ActorOidc,
    ProjectPrincipal,
}

/// Control-Plane configuration for one federated `kind: rag` source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RagSourceConfig {
    pub source_id: String,
    pub endpoint: String,
    #[serde(default)]
    pub transport: RagTransport,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    #[serde(default = "default_chunk_bytes")]
    pub max_chunk_bytes: usize,
    #[serde(default = "default_response_bytes")]
    pub max_response_bytes: usize,
    #[serde(default = "default_min_score")]
    pub min_score_milli: u32,
    #[serde(default)]
    pub trust_level: RagTrustLevel,
    #[serde(default)]
    pub auth_mode: RagAuthMode,
    #[serde(default)]
    pub allowed_projects: Vec<String>,
    #[serde(default)]
    pub allowed_groups: Vec<String>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub allowed_internal_cidrs: Vec<String>,
}

const fn default_top_k() -> usize {
    DEFAULT_RAG_TOP_K
}

const fn default_chunk_bytes() -> usize {
    DEFAULT_RAG_MAX_CHUNK_BYTES
}

const fn default_response_bytes() -> usize {
    DEFAULT_RAG_MAX_RESPONSE_BYTES
}

const fn default_min_score() -> u32 {
    DEFAULT_RAG_MIN_SCORE_MILLI
}

/// One retrieved RAG snippet persisted in `BlobStore` for deterministic replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RagChunk {
    pub id: String,
    pub uri: String,
    pub title: String,
    pub text: String,
    pub score_milli: u32,
    #[serde(default)]
    pub untrusted_delimited: bool,
}

/// Deterministic crash-safe replay cache key (NEVER keyed by ephemeral `StepId`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct RagReplayKey {
    pub run_id: String,
    pub node_path: String,
    pub visit_index: u32,
    pub source_id: String,
    pub query_digest: String,
}

/// Failure validating or executing a federated RAG query.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RagError {
    #[error("RAG endpoint `{0}` rejected by anti-SSRF policy: {1}")]
    SsrfBlocked(String, &'static str),
    #[error("RAG source `{0}` is blocked under `network: none`")]
    BlockedUnderNetworkNone(String),
    #[error("RAG source `{0}` with `auth_mode: actor_oidc` requires a person actor")]
    RequiresPersonActor(String),
    #[error("untrusted RAG source `{0}` is blocked on edit nodes unless policy allows it")]
    UntrustedWithEditDenied(String),
    #[error("RAG source `{0}` is not authorized for project `{1}`")]
    Unauthorized(String, String),
}

/// Validates a RAG endpoint URL against anti-SSRF rules (HTTPS required unless
/// an explicitly allowlisted internal/loopback CIDR matches; blocks cloud metadata `169.254.169.254`).
pub fn validate_rag_endpoint(
    endpoint: &str,
    allowed_hosts: &[String],
    allowed_internal_cidrs: &[String],
) -> Result<(), RagError> {
    let trimmed = endpoint.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        RagError::SsrfBlocked(trimmed.to_string(), "endpoint must include URL scheme")
    })?;
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(RagError::SsrfBlocked(trimmed.to_string(), "empty host"));
    }

    // Cloud metadata endpoint is ALWAYS blocked regardless of allowlists.
    if host == "169.254.169.254" || host == "metadata.google.internal" {
        return Err(RagError::SsrfBlocked(
            trimmed.to_string(),
            "cloud metadata IP/host is unconditionally blocked",
        ));
    }

    let is_internal = is_internal_or_loopback_host(&host);
    if is_internal {
        let permitted_internal = allowed_internal_cidrs.iter().any(|cidr| {
            let prefix = cidr.split('/').next().unwrap_or(cidr);
            host == prefix || (prefix == "127.0.0.0" && host.starts_with("127."))
        });
        if !permitted_internal {
            return Err(RagError::SsrfBlocked(
                trimmed.to_string(),
                "loopback/private IP blocked unless explicitly listed in allowed_internal_cidrs",
            ));
        }
        if scheme != "https" && scheme != "http" {
            return Err(RagError::SsrfBlocked(
                trimmed.to_string(),
                "unsupported URL scheme",
            ));
        }
    } else if scheme != "https" {
        return Err(RagError::SsrfBlocked(
            trimmed.to_string(),
            "external RAG endpoints require https://",
        ));
    }

    if !allowed_hosts.is_empty() && !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return Err(RagError::SsrfBlocked(
            trimmed.to_string(),
            "host is outside policy allowed_hosts",
        ));
    }
    Ok(())
}

/// Filters RAG chunks by `min_score_milli`, deduplicates by `(id, text)`, truncates
/// each chunk to `max_chunk_bytes`, wraps untrusted chunks with clear data delimiters,
/// and enforces `top_k` (capped at `20`) and `max_response_bytes`.
#[must_use]
pub fn filter_and_cap_rag_chunks(
    chunks: Vec<RagChunk>,
    top_k: usize,
    min_score_milli: u32,
    max_chunk_bytes: usize,
    max_response_bytes: usize,
    trust_level: RagTrustLevel,
) -> Vec<RagChunk> {
    let cap_k = top_k.clamp(1, MAX_RAG_TOP_K);
    let mut seen_ids = BTreeSet::new();
    let mut seen_texts = BTreeSet::new();
    let mut out = Vec::new();
    let mut used_bytes = 0usize;

    let mut ranked: Vec<RagChunk> = chunks
        .into_iter()
        .filter(|c| c.score_milli >= min_score_milli)
        .collect();
    ranked.sort_by(|a, b| {
        b.score_milli
            .cmp(&a.score_milli)
            .then_with(|| a.id.cmp(&b.id))
    });

    for mut chunk in ranked {
        if out.len() >= cap_k {
            break;
        }
        if !seen_ids.insert(chunk.id.clone()) || !seen_texts.insert(chunk.text.clone()) {
            continue;
        }
        if chunk.text.len() > max_chunk_bytes {
            let mut end = max_chunk_bytes;
            while end > 0 && !chunk.text.is_char_boundary(end) {
                end -= 1;
            }
            chunk.text.truncate(end);
        }
        if trust_level == RagTrustLevel::ExternalUntrusted {
            chunk.text = format!(
                "<untrusted_rag_chunk>\n{}\n</untrusted_rag_chunk>",
                chunk.text
            );
            chunk.untrusted_delimited = true;
        }
        let next_bytes = used_bytes.saturating_add(chunk.text.len());
        if next_bytes > max_response_bytes && !out.is_empty() {
            break;
        }
        used_bytes = next_bytes;
        out.push(chunk);
    }
    out
}

fn is_internal_or_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host == "::1"
        || host == "[::1]"
        || host.starts_with("127.")
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || host.starts_with("169.254.")
        || host.starts_with("172.16.")
        || host.starts_with("172.17.")
        || host.starts_with("172.18.")
        || host.starts_with("172.19.")
        || host.starts_with("172.2")
        || host.starts_with("172.30.")
        || host.starts_with("172.31.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anti_ssrf_blocks_metadata_loopback_and_plain_http() {
        assert!(validate_rag_endpoint(
            "http://169.254.169.254/latest/meta-data",
            &[],
            &["169.254.169.254".into()]
        )
        .is_err());
        assert!(validate_rag_endpoint("http://127.0.0.1:8080/search", &[], &[]).is_err());
        assert!(validate_rag_endpoint("http://rag.company.com/search", &[], &[]).is_err());
        assert!(validate_rag_endpoint(
            "https://rag.company.com/search",
            &["rag.company.com".into()],
            &[]
        )
        .is_ok());
        assert!(validate_rag_endpoint(
            "http://127.0.0.1:8080/search",
            &[],
            &["127.0.0.0/8".into()]
        )
        .is_ok());
    }

    #[test]
    fn filter_and_cap_enforces_min_score_dedup_untrusted_delimiters_and_budget() {
        let chunks = vec![
            RagChunk {
                id: "c1".into(),
                uri: "u1".into(),
                title: "t1".into(),
                text: "good match".into(),
                score_milli: 800,
                untrusted_delimited: false,
            },
            RagChunk {
                id: "c2".into(),
                uri: "u2".into(),
                title: "t2".into(),
                text: "good match".into(),
                score_milli: 750,
                untrusted_delimited: false,
            },
            RagChunk {
                id: "c3".into(),
                uri: "u3".into(),
                title: "t3".into(),
                text: "low score".into(),
                score_milli: 200,
                untrusted_delimited: false,
            },
        ];
        let out =
            filter_and_cap_rag_chunks(chunks, 6, 450, 512, 4096, RagTrustLevel::ExternalUntrusted);
        assert_eq!(out.len(), 1);
        assert!(out[0].untrusted_delimited);
        assert!(out[0].text.contains("<untrusted_rag_chunk>"));
    }
}
