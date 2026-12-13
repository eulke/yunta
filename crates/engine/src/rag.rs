//! Control-Plane-only federated `kind: rag` adapter enforcing HTTPS (`reqwest` + `rustls`),
//! DNS-resolving anti-SSRF validation (`ipnet`), no-redirect policy, bounded streaming reads,
//! HTTP `/search` and MCP Streamable HTTP (`tools/call`) transports, `actor_oidc` token
//! forwarding, secret redaction, `BlobStore` snippet persistence, and crash-safe deterministic
//! replay keyed strictly by `(run_id, node_path, visit_index, source_id, query_digest)`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Certificate, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;
use yunta_domain::event::{ActorKind, KnowledgeOp, KnowledgeStatus};
use yunta_domain::id::{Digest, NodePath, RunId, SourceId, StepId};
use yunta_domain::rag::{
    filter_and_cap_rag_chunks, validate_rag_endpoint, validate_resolved_rag_ip, RagAuthMode,
    RagChunk, RagError, RagReplayKey, RagSourceConfig, RagTransport, RagTrustLevel,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::env::SecretRedactor;
use yunta_store::traits::BlobStore;

/// Maximum blob size permitted for persisted RAG snippet responses (`4 MiB`).
const MAX_RAG_BLOB_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum raw HTTP response bytes buffered from a RAG server before aborting (`1 MiB`).
const MAX_RAG_WIRE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Context describing one live RAG query from an agent node visit or RPC call.
#[derive(Debug, Clone)]
pub struct RagQueryContext {
    pub run_id: RunId,
    pub node_path: NodePath,
    pub visit_index: u32,
    pub step_id: StepId,
    pub project_id: String,
    pub actor_kind: ActorKind,
    pub actor_groups: Vec<String>,
    pub actor_subject: Option<String>,
    pub actor_oidc_token: Option<String>,
    pub project_attributes: BTreeMap<String, Value>,
    pub network_is_none: bool,
    pub node_is_edit: bool,
    pub policy_allow_untrusted_with_edit: bool,
    /// Enables deterministic replay cache read/write for run-scoped execution.
    /// Ad-hoc RPC queries (`knowledge.search`) set this to `false` so responses never leak across users.
    pub use_replay_cache: bool,
}

/// Outcome of executing or replaying one federated RAG query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RagQueryResult {
    pub source_id: String,
    pub query_digest: Digest,
    pub result_digest: Digest,
    pub status: KnowledgeStatus,
    pub from_replay_cache: bool,
    pub chunks: Vec<RagChunk>,
}

#[derive(Debug, Deserialize)]
struct WireRagChunk {
    #[serde(default)]
    id: String,
    #[serde(default)]
    uri: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    score_milli: Option<u32>,
    #[serde(default)]
    score: Option<f64>,
}

impl WireRagChunk {
    fn into_rag_chunk(self) -> RagChunk {
        let score_milli = self.score_milli.unwrap_or_else(|| {
            self.score
                .map(|s| {
                    let clamped = s.clamp(0.0, 1.0);
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let milli = (clamped * 1000.0).round() as u32;
                    milli
                })
                .unwrap_or(0)
        });
        RagChunk {
            id: self.id,
            uri: self.uri,
            title: self.title,
            text: self.text,
            score_milli,
            untrusted_delimited: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WireRagResponse {
    #[serde(default)]
    chunks: Vec<WireRagChunk>,
}

/// Custom DNS resolver enforcing anti-SSRF IP validation (`ipnet` + IMDS block) on EVERY
/// resolved address before `reqwest` opens a TCP/TLS connection.
struct SsrfSafeDnsResolver {
    allowed_internal_cidrs: Vec<String>,
}

impl Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let allowed = self.allowed_internal_cidrs.clone();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolution for `{host}` returned no addresses"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if let Err(reason) = validate_resolved_rag_ip(addr.ip(), &allowed) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("SSRF blocked `{host}` -> {}: {reason}", addr.ip()),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Control-Plane broker owning registered `kind: rag` sources, per-`source_id`
/// credentials, optional custom CA roots, and the deterministic replay cache.
pub struct RagBroker {
    sources: Mutex<BTreeMap<String, RagSourceConfig>>,
    credentials: Mutex<BTreeMap<String, String>>,
    replay_cache: Mutex<BTreeMap<RagReplayKey, Digest>>,
    extra_root_certs: Mutex<Vec<Certificate>>,
}

impl Default for RagBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl RagBroker {
    /// Creates an empty [`RagBroker`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            sources: Mutex::new(BTreeMap::new()),
            credentials: Mutex::new(BTreeMap::new()),
            replay_cache: Mutex::new(BTreeMap::new()),
            extra_root_certs: Mutex::new(Vec::new()),
        }
    }

    /// Registers an additional trusted PEM CA certificate for internal enterprise or test
    /// HTTPS RAG endpoints (never disabling TLS certificate verification).
    pub fn add_extra_root_cert_pem(&self, pem: &[u8]) -> Result<(), ProtocolError> {
        let cert = Certificate::from_pem(pem).map_err(|e| {
            ProtocolError::invalid("rag_ca_cert", format!("invalid PEM root certificate: {e}"))
        })?;
        let mut guard = self.extra_root_certs.lock().map_err(|_| lock_err())?;
        guard.push(cert);
        Ok(())
    }

    /// Registers a `kind: rag` source after validating its endpoint against anti-SSRF rules.
    pub fn register_source(&self, spec: RagSourceConfig) -> Result<(), ProtocolError> {
        validate_rag_endpoint(
            &spec.endpoint,
            &spec.allowed_hosts,
            &spec.allowed_internal_cidrs,
        )
        .map_err(rag_err)?;
        let mut guard = self.sources.lock().map_err(|_| lock_err())?;
        guard.insert(spec.source_id.clone(), spec);
        Ok(())
    }

    /// Lists all registered `kind: rag` sources.
    pub fn sources(&self) -> Result<Vec<RagSourceConfig>, ProtocolError> {
        let guard = self.sources.lock().map_err(|_| lock_err())?;
        Ok(guard.values().cloned().collect())
    }

    /// Returns `true` when `source_id` is registered as a `kind: rag` source.
    #[must_use]
    pub fn has_source(&self, source_id: &str) -> bool {
        self.sources
            .lock()
            .ok()
            .is_some_and(|g| g.contains_key(source_id))
    }

    /// Binds a bearer credential strictly to `source_id` (preventing Confused Deputy leakage).
    pub fn set_credential(
        &self,
        source_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<(), ProtocolError> {
        let mut guard = self.credentials.lock().map_err(|_| lock_err())?;
        guard.insert(source_id.into(), token.into());
        Ok(())
    }

    /// Rehydrates the replay cache from recorded `KnowledgeConsulted` events (ignoring `timeout | error`).
    pub fn seed_replay_hit(
        &self,
        key: RagReplayKey,
        result_digest: Digest,
        status: KnowledgeStatus,
    ) -> Result<(), ProtocolError> {
        if status != KnowledgeStatus::Ok {
            return Ok(());
        }
        let mut cache = self.replay_cache.lock().map_err(|_| lock_err())?;
        cache.insert(key, result_digest);
        Ok(())
    }

    /// Executes or deterministically replays a RAG query against `source_id`.
    ///
    /// Replay lookups key strictly on `(run_id, node_path, visit_index, source_id, query_digest)`
    /// so crash/resume hits the stored `BlobStore` result even when the live RAG server is offline.
    /// `timeout` and `error` results are NEVER cached for replay.
    pub async fn query<B: BlobStore>(
        &self,
        source_id: &str,
        raw_query: &str,
        ctx: &RagQueryContext,
        redactor: &SecretRedactor,
        blobs: &Arc<B>,
    ) -> Result<(RagQueryResult, KnowledgeOp, SourceId), ProtocolError> {
        let spec = {
            let guard = self.sources.lock().map_err(|_| lock_err())?;
            guard
                .get(source_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("rag_source", source_id))?
        };

        // 1. Hard blocks & RBAC strictly before any network call.
        if ctx.network_is_none {
            return Err(rag_err(RagError::BlockedUnderNetworkNone(
                spec.source_id.clone(),
            )));
        }
        if spec.auth_mode == RagAuthMode::ActorOidc && ctx.actor_kind != ActorKind::Person {
            return Err(rag_err(RagError::RequiresPersonActor(
                spec.source_id.clone(),
            )));
        }
        if spec.trust_level == RagTrustLevel::ExternalUntrusted
            && ctx.node_is_edit
            && !ctx.policy_allow_untrusted_with_edit
        {
            return Err(rag_err(RagError::UntrustedWithEditDenied(
                spec.source_id.clone(),
            )));
        }
        if !is_rag_authorized(&spec, &ctx.project_id, &ctx.actor_groups) {
            return Err(rag_err(RagError::Unauthorized(
                spec.source_id.clone(),
                ctx.project_id.clone(),
            )));
        }
        validate_rag_endpoint(
            &spec.endpoint,
            &spec.allowed_hosts,
            &spec.allowed_internal_cidrs,
        )
        .map_err(rag_err)?;

        // 2. Redact outgoing query and compute deterministic replay key (NEVER StepId!).
        let clean_query = redactor.redact(raw_query);
        let query_digest = Digest::of_bytes(clean_query.as_bytes());
        let replay_key = RagReplayKey {
            run_id: ctx.run_id.as_str().to_string(),
            node_path: ctx.node_path.as_str().to_string(),
            visit_index: ctx.visit_index,
            source_id: spec.source_id.clone(),
            query_digest: query_digest.as_str().to_string(),
        };
        let typed_source = SourceId::parse(&spec.source_id).unwrap_or_else(|_| SourceId::example());

        // 3. Deterministic replay cache lookup (run-scoped only; disabled for ad-hoc RPC calls).
        if ctx.use_replay_cache {
            let cached_digest = {
                let cache = self.replay_cache.lock().map_err(|_| lock_err())?;
                cache.get(&replay_key).cloned()
            };
            if let Some(res_digest) = cached_digest {
                let raw = blobs.get(&res_digest).map_err(|e| {
                    ProtocolError::new(ErrorCode::Internal, Some("blob"), e.to_string())
                })?;
                let chunks: Vec<RagChunk> = serde_json::from_slice(&raw).unwrap_or_default();
                return Ok((
                    RagQueryResult {
                        source_id: spec.source_id,
                        query_digest,
                        result_digest: res_digest,
                        status: KnowledgeStatus::Ok,
                        from_replay_cache: true,
                        chunks,
                    },
                    KnowledgeOp::RagSearch,
                    typed_source,
                ));
            }
        }

        // 4. Select credential according to `auth_mode` (strictly per-source or actor OIDC token).
        let stored_cred = self
            .credentials
            .lock()
            .ok()
            .and_then(|g| g.get(&spec.source_id).cloned());
        let bearer = match spec.auth_mode {
            RagAuthMode::ActorOidc => {
                let Some(token) = ctx
                    .actor_oidc_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                else {
                    return Err(ProtocolError::new(
                        ErrorCode::Unauthenticated,
                        Some("rag_actor_oidc_token_required"),
                        format!(
                            "RAG source `{}` requires an actor OIDC bearer token (`auth_mode: actor_oidc`)",
                            spec.source_id
                        ),
                    ));
                };
                Some(token)
            }
            RagAuthMode::ProjectPrincipal => stored_cred,
        };

        // Build forwarded attribute filter subset (strictly allowlisted by `forward_attributes`).
        let mut filters = BTreeMap::new();
        for key in &spec.forward_attributes {
            if let Some(val) = ctx.project_attributes.get(key) {
                filters.insert(key.clone(), val.clone());
            }
        }
        let actor_context = json!({
            "project_id": ctx.project_id,
            "subject": ctx.actor_subject,
            "groups": ctx.actor_groups,
        });

        let extra_certs = self
            .extra_root_certs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let timeout = Duration::from_secs(spec.timeout_secs.max(1));
        let client = build_ssrf_safe_client(&spec.allowed_internal_cidrs, timeout, &extra_certs)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("rag_client"), e))?;

        let (status, chunks) = match execute_rag_request(
            &client,
            &spec,
            &clean_query,
            &filters,
            &actor_context,
            bearer.as_deref(),
            timeout,
        )
        .await
        {
            Ok(raw_chunks) => {
                let filtered = filter_and_cap_rag_chunks(
                    raw_chunks,
                    spec.top_k,
                    spec.min_score_milli,
                    spec.max_chunk_bytes,
                    spec.max_response_bytes,
                    spec.trust_level,
                );
                (KnowledgeStatus::Ok, filtered)
            }
            Err(RagCallFailure::Timeout) => (KnowledgeStatus::Timeout, Vec::new()),
            Err(RagCallFailure::Error) => (KnowledgeStatus::Error, Vec::new()),
        };

        let persisted = serde_json::to_vec(&chunks).unwrap_or_default();
        let result_digest = blobs
            .put(&persisted, MAX_RAG_BLOB_BYTES)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("blob"), e.to_string()))?;

        // ONLY cache `KnowledgeStatus::Ok` for run-scoped queries — NEVER cache `Timeout`, `Error`, or ad-hoc RPCs!
        if ctx.use_replay_cache && status == KnowledgeStatus::Ok {
            if let Ok(mut cache) = self.replay_cache.lock() {
                cache.insert(replay_key, result_digest.clone());
            }
        }

        Ok((
            RagQueryResult {
                source_id: spec.source_id,
                query_digest,
                result_digest,
                status,
                from_replay_cache: false,
                chunks,
            },
            KnowledgeOp::RagSearch,
            typed_source,
        ))
    }
}

enum RagCallFailure {
    Timeout,
    Error,
}

fn build_ssrf_safe_client(
    allowed_internal_cidrs: &[String],
    timeout: Duration,
    extra_certs: &[Certificate],
) -> Result<Client, String> {
    let resolver = Arc::new(SsrfSafeDnsResolver {
        allowed_internal_cidrs: allowed_internal_cidrs.to_vec(),
    });
    let mut builder = Client::builder()
        .dns_resolver(resolver)
        .redirect(RedirectPolicy::none())
        .timeout(timeout)
        .connect_timeout(timeout);
    for cert in extra_certs {
        builder = builder.add_root_certificate(cert.clone());
    }
    builder
        .build()
        .map_err(|e| format!("failed to build RAG HTTPS client: {e}"))
}

async fn execute_rag_request(
    client: &Client,
    spec: &RagSourceConfig,
    clean_query: &str,
    filters: &BTreeMap<String, Value>,
    actor_context: &Value,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<Vec<RagChunk>, RagCallFailure> {
    let (target_url, payload, accept_header) = match spec.transport {
        RagTransport::Http => {
            let mut url = Url::parse(&spec.endpoint).map_err(|_| RagCallFailure::Error)?;
            if url.path().is_empty() || url.path() == "/" {
                url.set_path("/search");
            }
            let body = json!({
                "query": clean_query,
                "filters": filters,
                "top_k": spec.top_k,
                "project_id": actor_context.get("project_id").and_then(Value::as_str).unwrap_or(""),
                "actor_context": actor_context,
            });
            (url.to_string(), body, "application/json")
        }
        RagTransport::McpStreamableHttp => {
            let tool_name = spec.tool_name.as_deref().unwrap_or("search");
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": {
                        "query": clean_query,
                        "filters": filters,
                        "top_k": spec.top_k,
                        "actor_context": actor_context,
                    }
                }
            });
            (
                spec.endpoint.clone(),
                body,
                "application/json, text/event-stream",
            )
        }
    };

    let mut req = client
        .post(&target_url)
        .header(reqwest::header::ACCEPT, accept_header)
        .json(&payload);
    if let Some(tok) = bearer {
        req = req.bearer_auth(tok);
    }

    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| RagCallFailure::Timeout)?
        .map_err(|e| {
            if e.is_timeout() {
                RagCallFailure::Timeout
            } else {
                RagCallFailure::Error
            }
        })?;

    if !resp.status().is_success() {
        return Err(RagCallFailure::Error);
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let body_bytes = read_bounded_response(resp, timeout, MAX_RAG_WIRE_RESPONSE_BYTES).await?;

    match spec.transport {
        RagTransport::Http => parse_http_rag_chunks(&body_bytes),
        RagTransport::McpStreamableHttp => parse_mcp_rag_chunks(&body_bytes, &content_type),
    }
}

async fn read_bounded_response(
    mut resp: reqwest::Response,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, RagCallFailure> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(RagCallFailure::Timeout);
        }
        let next = tokio::time::timeout(deadline - now, resp.chunk())
            .await
            .map_err(|_| RagCallFailure::Timeout)?
            .map_err(|_| RagCallFailure::Error)?;
        let Some(chunk) = next else {
            break;
        };
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(RagCallFailure::Error);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn parse_http_rag_chunks(body: &[u8]) -> Result<Vec<RagChunk>, RagCallFailure> {
    let parsed: WireRagResponse =
        serde_json::from_slice(body).map_err(|_| RagCallFailure::Error)?;
    Ok(parsed
        .chunks
        .into_iter()
        .map(WireRagChunk::into_rag_chunk)
        .collect())
}

fn parse_mcp_rag_chunks(body: &[u8], content_type: &str) -> Result<Vec<RagChunk>, RagCallFailure> {
    let json_val: Value = if content_type.contains("text/event-stream") {
        let text = std::str::from_utf8(body).map_err(|_| RagCallFailure::Error)?;
        let mut last_data: Option<Value> = None;
        for line in text.lines() {
            if let Some(payload) = line.strip_prefix("data:") {
                let trimmed = payload.trim();
                if !trimmed.is_empty() && trimmed != "[DONE]" {
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        last_data = Some(v);
                    }
                }
            }
        }
        last_data.ok_or(RagCallFailure::Error)?
    } else {
        serde_json::from_slice(body).map_err(|_| RagCallFailure::Error)?
    };

    if json_val.get("error").is_some() {
        return Err(RagCallFailure::Error);
    }
    let result = json_val.get("result").unwrap_or(&json_val);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(RagCallFailure::Error);
    }
    if let Some(structured) = result.get("structuredContent") {
        if let Ok(parsed) = serde_json::from_value::<WireRagResponse>(structured.clone()) {
            return Ok(parsed
                .chunks
                .into_iter()
                .map(WireRagChunk::into_rag_chunk)
                .collect());
        }
    }
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let mut plain_chunks = Vec::new();
        for (idx, item) in content.iter().enumerate() {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                if let Ok(parsed) = serde_json::from_str::<WireRagResponse>(text) {
                    return Ok(parsed
                        .chunks
                        .into_iter()
                        .map(WireRagChunk::into_rag_chunk)
                        .collect());
                }
                if !text.trim().is_empty() {
                    plain_chunks.push(RagChunk {
                        id: format!("mcp-chunk-{idx}"),
                        uri: item
                            .get("uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        title: item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("mcp-result")
                            .to_string(),
                        text: text.to_string(),
                        score_milli: 1_000,
                        untrusted_delimited: false,
                    });
                }
            }
        }
        if !plain_chunks.is_empty() {
            return Ok(plain_chunks);
        }
    }
    if let Ok(parsed) = serde_json::from_value::<WireRagResponse>(result.clone()) {
        return Ok(parsed
            .chunks
            .into_iter()
            .map(WireRagChunk::into_rag_chunk)
            .collect());
    }
    Err(RagCallFailure::Error)
}

fn is_rag_authorized(spec: &RagSourceConfig, project_id: &str, actor_groups: &[String]) -> bool {
    if !spec.allowed_projects.is_empty()
        && !spec.allowed_projects.iter().any(|p| {
            if let Some(pref) = p.strip_suffix("/*") {
                project_id == pref || project_id.starts_with(&format!("{pref}/"))
            } else {
                p == project_id || p == "*"
            }
        })
    {
        return false;
    }
    if !spec.allowed_groups.is_empty()
        && !spec
            .allowed_groups
            .iter()
            .any(|g| actor_groups.iter().any(|ag| ag == g))
    {
        return false;
    }
    true
}

fn rag_err(err: RagError) -> ProtocolError {
    let (code, rule) = match &err {
        RagError::SsrfBlocked(_, _) => (ErrorCode::Forbidden, "rag_ssrf_blocked"),
        RagError::BlockedUnderNetworkNone(_) => (ErrorCode::Refused, "rag_network_none"),
        RagError::RequiresPersonActor(_) => (ErrorCode::Refused, "requires_person_actor"),
        RagError::UntrustedWithEditDenied(_) => (ErrorCode::Forbidden, "rag_untrusted_edit"),
        RagError::Unauthorized(_, _) => (ErrorCode::Forbidden, "rag_unauthorized"),
    };
    ProtocolError::new(code, Some(rule), err.to_string())
}

fn lock_err() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        Some("lock"),
        "rag broker lock poisoned",
    )
}
