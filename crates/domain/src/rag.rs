//! Federated `kind: rag` knowledge configuration, anti-SSRF endpoint validation,
//! deterministic replay keying `(run_id, node_path, visit_index, source_id, query_digest)`,
//! and bounded chunk filtering/deduplication (`wasm32`-ready).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::{Host, Url};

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

/// Default RAG HTTP/MCP request timeout in seconds (`10` seconds).
pub const DEFAULT_RAG_TIMEOUT_SECS: u64 = 10;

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
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub forward_attributes: Vec<String>,
}

impl Default for RagSourceConfig {
    fn default() -> Self {
        Self {
            source_id: String::new(),
            endpoint: String::new(),
            transport: RagTransport::Http,
            tool_name: None,
            top_k: DEFAULT_RAG_TOP_K,
            max_chunk_bytes: DEFAULT_RAG_MAX_CHUNK_BYTES,
            max_response_bytes: DEFAULT_RAG_MAX_RESPONSE_BYTES,
            min_score_milli: DEFAULT_RAG_MIN_SCORE_MILLI,
            trust_level: RagTrustLevel::ExternalUntrusted,
            auth_mode: RagAuthMode::ActorOidc,
            allowed_projects: Vec::new(),
            allowed_groups: Vec::new(),
            allowed_hosts: Vec::new(),
            allowed_internal_cidrs: Vec::new(),
            timeout_secs: DEFAULT_RAG_TIMEOUT_SECS,
            forward_attributes: Vec::new(),
        }
    }
}

const fn default_timeout_secs() -> u64 {
    DEFAULT_RAG_TIMEOUT_SECS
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

/// Complete IANA / RFC 6890 non-global IPv4 CIDR ranges blocked unless explicitly allowed.
static NON_GLOBAL_V4_NETS: LazyLock<Vec<Ipv4Net>> = LazyLock::new(|| {
    [
        // RFC 1122 "this network"
        "0.0.0.0/8",
        // RFC 1918 private
        "10.0.0.0/8",
        // RFC 6598 CGNAT / shared address space
        "100.64.0.0/10",
        // RFC 1122 loopback
        "127.0.0.0/8",
        // RFC 3927 link-local & cloud IMDS
        "169.254.0.0/16",
        // RFC 1918 private
        "172.16.0.0/12",
        // RFC 6890 IETF protocol assignments
        "192.0.0.0/24",
        // RFC 5737 TEST-NET-1
        "192.0.2.0/24",
        // RFC 7526 retired 6to4 relay anycast
        "192.88.99.0/24",
        // RFC 1918 private
        "192.168.0.0/16",
        // RFC 2544 benchmarking
        "198.18.0.0/15",
        // RFC 5737 TEST-NET-2
        "198.51.100.0/24",
        // RFC 5737 TEST-NET-3
        "203.0.113.0/24",
        // RFC 5771 multicast
        "224.0.0.0/4",
        // RFC 1112 reserved & limited broadcast 255.255.255.255/32
        "240.0.0.0/4",
    ]
    .iter()
    .filter_map(|cidr| cidr.parse().ok())
    .collect()
});

/// Complete IANA / RFC 6890 non-global IPv6 CIDR ranges blocked unless explicitly allowed.
static NON_GLOBAL_V6_NETS: LazyLock<Vec<Ipv6Net>> = LazyLock::new(|| {
    [
        // RFC 4291 unspecified
        "::/128",
        // RFC 4291 loopback
        "::1/128",
        // RFC 4291 retired IPv4-compatible addresses
        "::/96",
        // RFC 4291 IPv4-mapped (also unwrapped to IPv4 check)
        "::ffff:0:0/96",
        // RFC 6890 IPv4-translated non-global prefix
        "::ffff:0:0:0/96",
        // RFC 6052 IPv4-IPv6 NAT64 well-known prefix
        "64:ff9b::/96",
        // RFC 8215 IPv4-IPv6 local-use NAT64
        "64:ff9b:1::/48",
        // RFC 6666 discard-only
        "100::/64",
        // RFC 3849 documentation
        "2001:db8::/32",
        // RFC 2928 IETF protocol assignments (incl. Teredo)
        "2001::/23",
        // RFC 3056 6to4 (can embed private IPv4)
        "2002::/16",
        // RFC 4193 Unique Local Addresses (ULA)
        "fc00::/7",
        // RFC 4291 link-local unicast
        "fe80::/10",
        // RFC 3879 retired site-local
        "fec0::/10",
        // RFC 4291 multicast
        "ff00::/8",
    ]
    .iter()
    .filter_map(|cidr| cidr.parse().ok())
    .collect()
});

/// Returns `true` if `ip` lies in any IANA/RFC 6890 non-global IPv4 or IPv6 range
/// (private, loopback, link-local, IMDS, CGNAT, NAT64, IPv4-mapped, ULA, multicast, etc.).
#[must_use]
pub fn is_non_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => NON_GLOBAL_V4_NETS.iter().any(|net| net.contains(&v4)),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return NON_GLOBAL_V4_NETS.iter().any(|net| net.contains(&v4));
            }
            NON_GLOBAL_V6_NETS.iter().any(|net| net.contains(&v6))
        }
    }
}

/// Returns `true` if `ip` is a cloud instance metadata address (`169.254.0.0/16`,
/// IPv4-mapped `::ffff:169.254.0.0/112`, or AWS EC2 IPv6 IMDS `fd00:ec2::254`).
#[must_use]
pub fn is_cloud_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.octets()[0] == 169 && v4.octets()[1] == 254,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.octets()[0] == 169 && v4.octets()[1] == 254;
            }
            v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
        }
    }
}

/// Validates a DNS-resolved `IpAddr` against anti-SSRF rules before opening a socket.
///
/// Unconditionally blocks cloud instance metadata addresses (`169.254.0.0/16`,
/// `::ffff:169.254.0.0/112`, `fd00:ec2::254`), and blocks all IANA/RFC 6890 non-global
/// addresses unless explicitly matched by `allowed_internal_cidrs`.
pub fn validate_resolved_rag_ip(
    ip: IpAddr,
    allowed_internal_cidrs: &[String],
) -> Result<(), &'static str> {
    if is_cloud_metadata_ip(ip) {
        return Err("resolved cloud metadata IP is unconditionally blocked");
    }
    if !is_non_global_ip(ip) {
        return Ok(());
    }
    let permitted = allowed_internal_cidrs.iter().any(|entry| {
        let trimmed = entry.trim();
        let Ok(net) = trimmed
            .parse::<IpNet>()
            .or_else(|_| trimmed.parse::<IpAddr>().map(IpNet::from))
        else {
            return false;
        };
        if net.contains(&ip) {
            return true;
        }
        if let IpAddr::V6(v6) = ip {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return net.contains(&IpAddr::V4(v4));
            }
        }
        false
    });
    if !permitted {
        return Err("resolved non-global IP is not in `server.knowledge.allowed_internal_cidrs`");
    }
    Ok(())
}

/// Validates a RAG endpoint URL using `url::Url` and `ipnet::IpNet` against anti-SSRF
/// rules (HTTPS required unless an explicitly allowlisted internal/loopback CIDR matches;
/// unconditionally blocks cloud metadata endpoints).
pub fn validate_rag_endpoint(
    endpoint: &str,
    allowed_hosts: &[String],
    allowed_internal_cidrs: &[String],
) -> Result<(), RagError> {
    let trimmed = endpoint.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        RagError::SsrfBlocked(
            trimmed.to_string(),
            "endpoint must be a valid URL with scheme",
        )
    })?;
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return Err(RagError::SsrfBlocked(
            trimmed.to_string(),
            "unsupported URL scheme",
        ));
    }
    let Some(host) = parsed.host() else {
        return Err(RagError::SsrfBlocked(trimmed.to_string(), "empty host"));
    };

    let (host_str, ip_opt) = match host {
        Host::Ipv4(v4) => (v4.to_string(), Some(IpAddr::V4(v4))),
        Host::Ipv6(v6) => (v6.to_string(), Some(IpAddr::V6(v6))),
        Host::Domain(dom) => {
            let lower = dom.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty() {
                return Err(RagError::SsrfBlocked(trimmed.to_string(), "empty host"));
            }
            (lower, None)
        }
    };

    // Cloud metadata endpoints are ALWAYS blocked regardless of allowlists.
    if host_str == "metadata.google.internal"
        || host_str == "metadata.goog"
        || ip_opt.is_some_and(is_cloud_metadata_ip)
    {
        return Err(RagError::SsrfBlocked(
            trimmed.to_string(),
            "cloud metadata IP/host is unconditionally blocked",
        ));
    }

    let is_localhost = host_str == "localhost" || host_str.ends_with(".localhost");
    let is_internal = is_localhost || ip_opt.is_some_and(is_non_global_ip);
    if is_internal {
        let permitted_internal = allowed_internal_cidrs.iter().any(|entry| {
            let trimmed_cidr = entry.trim();
            if trimmed_cidr.eq_ignore_ascii_case(&host_str) {
                return true;
            }
            let Ok(net) = trimmed_cidr
                .parse::<IpNet>()
                .or_else(|_| trimmed_cidr.parse::<IpAddr>().map(IpNet::from))
            else {
                return false;
            };
            if let Some(ip) = ip_opt {
                if net.contains(&ip) {
                    return true;
                }
                if let IpAddr::V6(v6) = ip {
                    if let Some(v4) = v6.to_ipv4_mapped() {
                        return net.contains(&IpAddr::V4(v4));
                    }
                }
                false
            } else if is_localhost {
                net.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST))
                    || net.contains(&IpAddr::V6(Ipv6Addr::LOCALHOST))
            } else {
                false
            }
        });
        if !permitted_internal {
            return Err(RagError::SsrfBlocked(
                trimmed.to_string(),
                "loopback/private IP blocked unless explicitly listed in allowed_internal_cidrs",
            ));
        }
    } else if scheme != "https" {
        return Err(RagError::SsrfBlocked(
            trimmed.to_string(),
            "external RAG endpoints require https://",
        ));
    }

    if !allowed_hosts.is_empty()
        && !allowed_hosts.iter().any(|h| {
            h.trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('.')
                .eq_ignore_ascii_case(&host_str)
        })
    {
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
        // IPv4-mapped IPv6 IMDS, AWS IPv6 IMDS, and decimal-encoded IMDS are always blocked.
        assert!(validate_rag_endpoint(
            "https://[::ffff:169.254.169.254]/latest",
            &[],
            &["::ffff:169.254.0.0/112".into()]
        )
        .is_err());
        assert!(validate_rag_endpoint(
            "https://[fd00:ec2::254]/latest",
            &[],
            &["fd00:ec2::/32".into()]
        )
        .is_err());
        assert!(validate_rag_endpoint("https://2852039166/latest", &[], &[]).is_err());
        // Bracketed IPv6 allowed_hosts matches cleanly.
        assert!(validate_rag_endpoint(
            "http://[::1]:8080/search",
            &["[::1]".into()],
            &["::1/128".into()]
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
