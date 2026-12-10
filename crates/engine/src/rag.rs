//! Control-Plane-only federated `kind: rag` adapter enforcing anti-SSRF host/CIDR
//! allowlists, RBAC, `network: none` hard blocks, `actor_oidc` person-actor checks,
//! secret redaction, `BlobStore` snippet persistence, and crash-safe deterministic
//! replay keyed strictly by `(run_id, node_path, visit_index, source_id, query_digest)`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use yunta_domain::event::{ActorKind, KnowledgeOp, KnowledgeStatus};
use yunta_domain::id::{Digest, NodePath, RunId, SourceId, StepId};
use yunta_domain::rag::{
    filter_and_cap_rag_chunks, validate_rag_endpoint, RagAuthMode, RagChunk, RagError,
    RagReplayKey, RagSourceConfig, RagTrustLevel,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_sandbox::env::SecretRedactor;
use yunta_store::traits::BlobStore;

/// Default HTTP RAG query timeout in seconds (`10` seconds).
const DEFAULT_RAG_TIMEOUT_SECS: u64 = 10;

/// Maximum blob size permitted for persisted RAG snippet responses (`4 MiB`).
const MAX_RAG_BLOB_BYTES: u64 = 4 * 1024 * 1024;

/// Context describing one live RAG query from an agent node visit.
#[derive(Debug, Clone)]
pub struct RagQueryContext {
    pub run_id: RunId,
    pub node_path: NodePath,
    pub visit_index: u32,
    pub step_id: StepId,
    pub project_id: String,
    pub actor_kind: ActorKind,
    pub actor_groups: Vec<String>,
    pub network_is_none: bool,
    pub node_is_edit: bool,
    pub policy_allow_untrusted_with_edit: bool,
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
struct WireRagResponse {
    #[serde(default)]
    chunks: Vec<RagChunk>,
}

/// Control-Plane broker owning registered `kind: rag` sources, per-`source_id`
/// credentials, and the deterministic replay cache.
pub struct RagBroker {
    sources: Mutex<BTreeMap<String, RagSourceConfig>>,
    credentials: Mutex<BTreeMap<String, String>>,
    replay_cache: Mutex<BTreeMap<RagReplayKey, Digest>>,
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
        }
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

        // 3. Deterministic replay cache lookup (works with live RAG server stopped!).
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

        // 4. Live HTTP POST to Control-Plane-authenticated RAG endpoint.
        let cred = self
            .credentials
            .lock()
            .ok()
            .and_then(|g| g.get(&spec.source_id).cloned());
        let body = serde_json::to_vec(&json!({
            "query": clean_query,
            "top_k": spec.top_k,
            "project_id": ctx.project_id,
        }))
        .unwrap_or_default();

        let live = tokio::time::timeout(
            Duration::from_secs(DEFAULT_RAG_TIMEOUT_SECS),
            http_post_json(&spec.endpoint, &body, cred.as_deref()),
        )
        .await;

        let (status, chunks) = match live {
            Ok(Ok(wire_bytes)) => match serde_json::from_slice::<WireRagResponse>(&wire_bytes) {
                Ok(parsed) => {
                    let filtered = filter_and_cap_rag_chunks(
                        parsed.chunks,
                        spec.top_k,
                        spec.min_score_milli,
                        spec.max_chunk_bytes,
                        spec.max_response_bytes,
                        spec.trust_level,
                    );
                    (KnowledgeStatus::Ok, filtered)
                }
                Err(_) => (KnowledgeStatus::Error, Vec::new()),
            },
            Ok(Err(_)) => (KnowledgeStatus::Error, Vec::new()),
            Err(_) => (KnowledgeStatus::Timeout, Vec::new()),
        };

        let persisted = serde_json::to_vec(&chunks).unwrap_or_default();
        let result_digest = blobs
            .put(&persisted, MAX_RAG_BLOB_BYTES)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("blob"), e.to_string()))?;

        // ONLY cache `KnowledgeStatus::Ok` — NEVER cache `Timeout` or `Error`!
        if status == KnowledgeStatus::Ok {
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

async fn http_post_json(
    endpoint: &str,
    body: &[u8],
    bearer: Option<&str>,
) -> Result<Vec<u8>, String> {
    let (_, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| "missing URL scheme".to_string())?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (
            rest.get(..idx).unwrap_or(rest),
            rest.get(idx..).unwrap_or("/"),
        ),
        None => (rest, "/search"),
    };
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };

    let mut stream = TcpStream::connect(&addr)
        .await
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let auth_header = bearer
        .map(|tok| format!("Authorization: Bearer {tok}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\n{auth_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full_req = Vec::with_capacity(req.len() + body.len());
    full_req.extend_from_slice(req.as_bytes());
    full_req.extend_from_slice(body);
    stream
        .write_all(&full_req)
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    let mut resp = Vec::new();
    stream
        .read_to_end(&mut resp)
        .await
        .map_err(|e| e.to_string())?;
    let header_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_string())?;
    let head = String::from_utf8_lossy(resp.get(..header_end).unwrap_or(&[]));
    let status_code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(500);
    if !(200..300).contains(&status_code) {
        return Err(format!("RAG HTTP status {status_code}"));
    }
    Ok(resp.get(header_end + 4..).unwrap_or(&[]).to_vec())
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
