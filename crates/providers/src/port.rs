//! Provider runtime port, session control handle, event stream, policy broker,
//! and error classification shared by all protocol drivers.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use globset::GlobSet;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;
use yunta_sandbox::confinement::{Confinement, SandboxBackend, SandboxError};
use yunta_sandbox::env::SecretRedactor;

use crate::declaration::{CapabilitySet, DegradedCapability, ProviderDeclaration, ProviderKind};
use crate::skills::{compile_writable_globs, verify_write_target, SkillSpec};

/// Heap-allocated [`Future`] returned by object-safe [`ProviderRuntime`] and [`SessionControl`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Error returned by a provider driver when opening or driving a session.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("session is already closed")]
    Closed,
    #[error("unsupported provider operation: {0}")]
    Unsupported(String),
}

/// One prompt turn delivered into an already-open session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub id: String,
    pub prompt: String,
}

/// Token and cost usage reported by a provider (always monotonic deltas per event).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: Option<f64>,
}

/// Lifecycle phase of an agent tool invocation observed on the protocol stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolPhase {
    Started,
    Finished { is_error: bool },
}

/// Authorization decision returned by a [`PolicyBroker`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    Deny { reason: String },
}

/// Reason a single turn finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    Interrupted,
    MaxTokens,
    Error { message: String },
}

/// Classified cause when a session ends abnormally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum SessionFailureCause {
    /// Transient rate limit (`429`, Retry-After, overloaded). Safe to schedule a retry.
    Limit {
        come_back_at: Option<String>,
        message: String,
    },
    /// Account billing or hard weekly/monthly quota exhaustion. Never silently retried as a brief limit.
    QuotaExhausted { message: String },
    /// Credentials missing, expired, or rejected (`401`/`403`).
    RefusedAuthentication { message: String },
    /// Malformed protocol frame or unexpected provider error.
    ProtocolError { message: String },
    /// Child process exited abnormally or was killed.
    Died {
        exit_code: Option<i32>,
        stderr_tail: String,
    },
    /// Child produced no output until watchdog timeout.
    Silent,
}

/// Terminal outcome of a closed session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SessionEnd {
    Clean,
    Failed(SessionFailureCause),
}

/// Events streamed from a live provider session to the engine or test harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEvent {
    Voice {
        delta: String,
    },
    ToolActivity {
        call_id: String,
        tool: String,
        phase: ToolPhase,
        detail: Option<String>,
    },
    Permission {
        tool: String,
        target: Option<String>,
        decision: PermissionDecision,
    },
    Usage(Usage),
    /// Advisory non-fatal warning from the provider. Never closes the session.
    Notice {
        severity: String,
        message: String,
    },
    CapabilityDegraded(DegradedCapability),
    TurnEnded {
        turn_id: String,
        stop_reason: StopReason,
        usage: Option<Usage>,
        response_text: String,
    },
    Ended(SessionEnd),
}

/// Broker queried by protocol drivers before approving file writes or shell commands,
/// and notified only after a file write completes without error.
pub trait PolicyBroker: Send + Sync {
    fn authorize_write(&self, path: &Path) -> PermissionDecision;
    fn authorize_command(&self, command: &str) -> PermissionDecision;
    fn on_file_written(&self, path: &Path);
}

/// Standard [`PolicyBroker`] enforcing `tree` containment, writable globs,
/// protected path carve-outs, and command allow/deny policy.
pub struct DefaultPolicyBroker {
    tree: PathBuf,
    writable_globs: GlobSet,
    protected: Vec<PathBuf>,
    allow_commands: bool,
    written_files: Mutex<Vec<PathBuf>>,
}

impl DefaultPolicyBroker {
    /// Constructs a broker allowing writes matching `writable_patterns` inside `tree`
    /// while excluding `protected`.
    pub fn new(
        tree: PathBuf,
        writable_patterns: &[String],
        protected: Vec<PathBuf>,
        allow_commands: bool,
    ) -> Result<Self, ProviderError> {
        let writable_globs = compile_writable_globs(writable_patterns)?;
        Ok(Self {
            tree,
            writable_globs,
            protected,
            allow_commands,
            written_files: Mutex::new(Vec::new()),
        })
    }

    /// Returns a snapshot of every file path recorded via [`PolicyBroker::on_file_written`].
    pub fn written_files(&self) -> Vec<PathBuf> {
        self.written_files
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl PolicyBroker for DefaultPolicyBroker {
    fn authorize_write(&self, path: &Path) -> PermissionDecision {
        match verify_write_target(&self.tree, path, &self.writable_globs, &self.protected) {
            Ok(_) => PermissionDecision::Allow,
            Err(reason) => PermissionDecision::Deny { reason },
        }
    }

    fn authorize_command(&self, _command: &str) -> PermissionDecision {
        if self.allow_commands {
            PermissionDecision::Allow
        } else {
            PermissionDecision::Deny {
                reason: "shell commands are not permitted in this step".to_string(),
            }
        }
    }

    fn on_file_written(&self, path: &Path) {
        if let Ok(mut guard) = self.written_files.lock() {
            guard.push(path.to_path_buf());
        }
    }
}

/// Complete specification passed to [`ProviderRuntime::open`].
pub struct SessionSpec {
    pub session_id: String,
    pub step_id: Option<String>,
    pub provider: ProviderDeclaration,
    /// Optional binary override (used by `DriverContract` to run compiled Rust doubles inside the real OS box).
    pub program_override: Option<PathBuf>,
    /// Extra arguments appended after protocol flags (used by tests or provider options).
    pub extra_args: Vec<String>,
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub tree: PathBuf,
    pub session_dir: PathBuf,
    pub confinement: Confinement,
    /// Unix domain socket exposed to the session via `yunta session-bridge --socket <path>`.
    pub mcp_socket: Option<PathBuf>,
    /// Path to the `yunta` executable invoked by provider MCP config for `session-bridge`.
    pub yunta_binary: Option<PathBuf>,
    pub skills: Vec<SkillSpec>,
    pub resume_handle: Option<String>,
    pub policy: Arc<dyn PolicyBroker>,
    pub redactor: SecretRedactor,
}

/// Control handle for an open persistent session.
pub trait SessionControl: Send + Sync {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>>;
    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>>;
    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>>;
    fn resume_handle(&self) -> Option<String>;
}

/// Open persistent provider session combining control handle and typed event stream.
pub struct Session {
    pub control: Arc<dyn SessionControl>,
    pub events: mpsc::Receiver<SessionEvent>,
    pub backend: SandboxBackend,
    pub capabilities: CapabilitySet,
}

/// Factory opening persistent sessions for one provider protocol family.
pub trait ProviderRuntime: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>>;
}

/// Classifies a provider error string into a typed [`SessionFailureCause`],
/// keeping account quota exhaustion distinct from transient rate limits.
pub fn classify_provider_error(raw: &str) -> SessionFailureCause {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("insufficient_quota")
        || lower.contains("quota_exhausted")
        || lower.contains("quota exceeded")
        || lower.contains("weekly limit")
        || lower.contains("usage limit")
        || lower.contains("credit balance")
        || lower.contains("billing")
        || lower.contains("out of extra usage")
        || lower.contains("hit your limit")
    {
        return SessionFailureCause::QuotaExhausted {
            message: raw.to_string(),
        };
    }

    if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("authentication")
        || lower.contains("login required")
    {
        return SessionFailureCause::RefusedAuthentication {
            message: raw.to_string(),
        };
    }

    if lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("overloaded")
        || lower.contains("retry after")
        || lower.contains("try again in")
    {
        return SessionFailureCause::Limit {
            come_back_at: extract_retry_hint(raw),
            message: raw.to_string(),
        };
    }

    SessionFailureCause::ProtocolError {
        message: raw.to_string(),
    }
}

fn extract_retry_hint(raw: &str) -> Option<String> {
    for marker in ["retry-after:", "retry after ", "resets "] {
        let lower = raw.to_ascii_lowercase();
        if let Some(pos) = lower.find(marker) {
            let tail = raw.get(pos + marker.len()..)?.trim();
            let token: String = tail
                .chars()
                .take_while(|c| !c.is_control() && *c != ',' && *c != ';')
                .collect();
            if !token.is_empty() {
                return Some(token.trim().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_quota_exhausted_separately_from_transient_rate_limit() {
        assert!(matches!(
            classify_provider_error("You've hit your limit · resets Dec 11 at 6pm"),
            SessionFailureCause::QuotaExhausted { .. }
        ));
        assert!(matches!(
            classify_provider_error("insufficient_quota: check billing plan"),
            SessionFailureCause::QuotaExhausted { .. }
        ));
        assert!(matches!(
            classify_provider_error("HTTP 429 rate limit exceeded, retry after 30s"),
            SessionFailureCause::Limit {
                come_back_at: Some(_),
                ..
            }
        ));
        assert!(matches!(
            classify_provider_error("401 Unauthorized: invalid api key"),
            SessionFailureCause::RefusedAuthentication { .. }
        ));
    }
}
